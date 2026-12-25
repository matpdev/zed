use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context as _, Result, anyhow};
use naga::valid::{Capabilities, ValidationFlags, Validator};

pub const DEFAULT_VERTEX_WGSL: &str = r#"
struct ShaderUniforms {
    resolution: vec2<f32>,
    time: f32,
    delta_time: f32,
    frame: f32,
    frame_rate: f32,
    _pad: vec2<f32>,
    mouse: vec4<f32>,
    date: vec4<f32>,
};

@group(0) @binding(0)
var<uniform> uniforms: ShaderUniforms;

struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vertex_index: u32) -> VertexOutput {
    var positions = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -3.0),
        vec2<f32>(3.0, 1.0),
        vec2<f32>(-1.0, 1.0),
    );
    let pos = positions[vertex_index];
    var out: VertexOutput;
    out.position = vec4<f32>(pos, 0.0, 1.0);
    out.uv = pos * 0.5 + vec2<f32>(0.5, 0.5);
    return out;
}
"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShaderLanguage {
    Glsl,
    Wgsl,
}

impl ShaderLanguage {
    pub fn from_path(path: &Path) -> Option<Self> {
        match path.extension().and_then(|ext| ext.to_str()) {
            Some("wgsl") => Some(Self::Wgsl),
            Some("frag" | "fsh" | "glsl") => Some(Self::Glsl),
            _ => None,
        }
    }
}

pub fn is_supported_shader_path(path: &Path) -> bool {
    ShaderLanguage::from_path(path).is_some()
}

pub fn compile_to_wgsl(
    source: &str,
    path: Option<&Path>,
    workspace_roots: &[PathBuf],
) -> Result<String> {
    let language = path
        .and_then(ShaderLanguage::from_path)
        .unwrap_or_else(|| {
            if source.contains("@fragment") || source.contains("fn ") {
                ShaderLanguage::Wgsl
            } else {
                ShaderLanguage::Glsl
            }
        });

    let expanded = preprocess_includes(source, path, workspace_roots, &mut HashSet::new(), 0);

    match language {
        ShaderLanguage::Wgsl => compile_wgsl(&expanded),
        ShaderLanguage::Glsl => compile_glsl(&expanded, path, workspace_roots),
    }
}

fn compile_wgsl(source: &str) -> Result<String> {
    let full_source = if source.contains("@vertex") {
        source.to_string()
    } else {
        format!("{DEFAULT_VERTEX_WGSL}\n{source}")
    };

    let module = naga::front::wgsl::parse_str(&full_source)
        .map_err(|err| anyhow!("{}", err.emit_to_string(&full_source)))?;
    Validator::new(ValidationFlags::all(), Capabilities::all())
        .validate(&module)
        .map_err(|err| anyhow!("WGSL validation error: {err}"))?;
    Ok(full_source)
}

fn compile_glsl(source: &str, path: Option<&Path>, workspace_roots: &[PathBuf]) -> Result<String> {
    let normalized = normalize_glsl_fragment(source);

    let mut frontend = naga::front::glsl::Frontend::default();
    let options = naga::front::glsl::Options::from(naga::ShaderStage::Fragment);
    let module = match frontend.parse(&options, &normalized) {
        Ok(module) => module,
        Err(naga_err) => {
            // Fallback to glslangValidator -> SPIR-V -> Naga WGSL when advanced GLSL features are used.
            match compile_glsl_via_glslang(&normalized, path, workspace_roots) {
                Ok(module) => module,
                Err(glslang_err) => {
                    let glslang_msg = glslang_err.to_string();
                    if !glslang_msg.contains("glslangValidator not available") {
                        return Err(anyhow!("GLSL compile error:\n{glslang_msg}"));
                    }
                    let details = naga_err
                        .errors
                        .into_iter()
                        .map(|err| err.to_string())
                        .collect::<Vec<_>>()
                        .join("\n");
                    return Err(anyhow!("GLSL compile error:\n{details}"));
                }
            }
        }
    };

    let info = Validator::new(ValidationFlags::all(), Capabilities::all())
        .validate(&module)
        .map_err(|err| anyhow!("Shader validation error: {err}"))?;

    let mut frag_wgsl = naga::back::wgsl::write_string(
        &module,
        &info,
        naga::back::wgsl::WriterFlags::empty(),
    )
    .context("Failed to translate shader to WGSL")?;

    // Ensure the fragment entry point is named `fs_main` for the preview pipeline.
    if !frag_wgsl.contains("fn fs_main(") {
        frag_wgsl = frag_wgsl.replace("fn main(", "fn fs_main(");
    }

    // Strip any duplicate ShaderUniforms/vs_main if not needed; prepend standard vertex stage.
    let combined = if frag_wgsl.contains("struct ShaderUniforms") {
        format!(
            "@vertex\nfn vs_main(@builtin(vertex_index) vertex_index: u32) -> @builtin(position) vec4<f32> {{\n    var positions = array<vec2<f32>, 3>(vec2<f32>(-1.0, -3.0), vec2<f32>(3.0, 1.0), vec2<f32>(-1.0, 1.0));\n    return vec4<f32>(positions[vertex_index], 0.0, 1.0);\n}}\n\n{frag_wgsl}"
        )
    } else {
        format!("{DEFAULT_VERTEX_WGSL}\n{frag_wgsl}")
    };

    Ok(combined)
}

fn compile_glsl_via_glslang(
    source: &str,
    path: Option<&Path>,
    workspace_roots: &[PathBuf],
) -> Result<naga::Module> {
    let spv_path = std::env::temp_dir().join(format!("zed_shader_preview_{}.spv", std::process::id()));
    let mut cmd = Command::new("glslangValidator");
    cmd.arg("-V")
        .arg("--stdin")
        .arg("-S")
        .arg("frag")
        .arg("-o")
        .arg(&spv_path);

    if let Some(file_path) = path
        && let Some(parent) = file_path.parent()
    {
        cmd.arg(format!("-I{}", parent.display()));
    }
    for root in workspace_roots {
        cmd.arg(format!("-I{}", root.display()));
        for sub in ["shaders", "assets/shaders", "src/shaders", "include"] {
            let dir = root.join(sub);
            if dir.is_dir() {
                cmd.arg(format!("-I{}", dir.display()));
            }
        }
    }

    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().context("glslangValidator not available")?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(source.as_bytes())?;
    }
    let output = child.wait_with_output()?;
    if !output.status.success() {
        let _ = std::fs::remove_file(&spv_path);
        let msg = String::from_utf8_lossy(&output.stdout);
        return Err(anyhow!("{msg}"));
    }

    let bytes = std::fs::read(&spv_path)?;
    let _ = std::fs::remove_file(&spv_path);

    naga::front::spv::parse_u8_slice(
        &bytes,
        &naga::front::spv::Options {
            adjust_coordinate_space: false,
            strict_capabilities: false,
            block_ctx_dump_prefix: None,
        },
    )
    .map_err(|err| anyhow!("SPIR-V parse error: {err}"))
}

fn normalize_glsl_fragment(source: &str) -> String {
    let has_version = source.lines().any(|line| line.trim_start().starts_with("#version"));
    let has_main_image = source.contains("mainImage(");

    if has_main_image {
        let body = source
            .lines()
            .filter(|line| !line.trim_start().starts_with("#version"))
            .collect::<Vec<_>>()
            .join("\n");
        return format!(
            r#"#version 450
layout(location = 0) out vec4 _zed_fragColor;

layout(set = 0, binding = 0) uniform ShaderUniforms {{
    vec2 u_resolution;
    float u_time;
    float u_delta_time;
    float u_frame;
    float u_frame_rate;
    vec2 _u_pad;
    vec4 u_mouse;
    vec4 u_date;
}};

#define iResolution vec3(u_resolution, 1.0)
#define iTime u_time
#define iTimeDelta u_delta_time
#define iFrame int(u_frame)
#define iFrameRate u_frame_rate
#define iMouse u_mouse
#define iDate u_date

{body}

void main() {{
    vec2 fragCoord = vec2(gl_FragCoord.x, u_resolution.y - gl_FragCoord.y);
    mainImage(_zed_fragColor, fragCoord);
}}
"#
        );
    }

    if !has_version {
        let body = source
            .lines()
            .filter(|line| !line.trim_start().starts_with("uniform float u_time;") && !line.trim_start().starts_with("uniform vec2 u_resolution;"))
            .collect::<Vec<_>>()
            .join("\n");
        return format!(
            r#"#version 450
layout(location = 0) out vec4 _zed_fragColor;
#define gl_FragColor _zed_fragColor

layout(set = 0, binding = 0) uniform ShaderUniforms {{
    vec2 u_resolution;
    float u_time;
    float u_delta_time;
    float u_frame;
    float u_frame_rate;
    vec2 _u_pad;
    vec4 u_mouse;
    vec4 u_date;
}};

#define iResolution vec3(u_resolution, 1.0)
#define iTime u_time
#define iTimeDelta u_delta_time
#define iFrame int(u_frame)
#define iFrameRate u_frame_rate
#define iMouse u_mouse
#define iDate u_date

{body}
"#
        );
    }

    source.to_string()
}

fn preprocess_includes(
    source: &str,
    current_path: Option<&Path>,
    workspace_roots: &[PathBuf],
    visited: &mut HashSet<PathBuf>,
    depth: usize,
) -> String {
    if depth >= 16 {
        return source.to_string();
    }
    let mut output = String::with_capacity(source.len());
    for line in source.lines() {
        let trimmed = line.trim();
        if let Some(inc_path) = parse_include_line(trimmed)
            && let Some(resolved) = resolve_include(current_path, inc_path, workspace_roots)
        {
            let canonical = resolved.canonicalize().unwrap_or(resolved);
            if visited.insert(canonical.clone())
                && let Ok(included) = std::fs::read_to_string(&canonical)
            {
                output.push_str(&preprocess_includes(
                    &included,
                    Some(&canonical),
                    workspace_roots,
                    visited,
                    depth + 1,
                ));
                output.push('\n');
                continue;
            }
            continue;
        }
        output.push_str(line);
        output.push('\n');
    }
    output
}

fn parse_include_line(trimmed: &str) -> Option<&str> {
    let rest = trimmed.strip_prefix("#include")?.trim();
    if let Some(inner) = rest.strip_prefix('"').and_then(|s| s.split('"').next()) {
        return Some(inner);
    }
    if let Some(inner) = rest.strip_prefix('<').and_then(|s| s.split('>').next()) {
        return Some(inner);
    }
    None
}

fn resolve_include(
    current_path: Option<&Path>,
    raw_include: &str,
    workspace_roots: &[PathBuf],
) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(path) = current_path
        && let Some(parent) = path.parent()
    {
        candidates.push(parent.join(raw_include));
        if let Some(grandparent) = parent.parent() {
            candidates.push(grandparent.join(raw_include));
            candidates.push(grandparent.join("include").join(raw_include));
        }
    }
    for root in workspace_roots {
        candidates.push(root.join(raw_include));
        candidates.push(root.join("shaders").join(raw_include));
        candidates.push(root.join("assets/shaders").join(raw_include));
        candidates.push(root.join("src/shaders").join(raw_include));
        candidates.push(root.join("include").join(raw_include));
    }
    candidates.into_iter().find(|candidate| candidate.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiles_shadertoy_glsl_with_includes() {
        let dir = std::env::temp_dir().join("shader_preview_compiler_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        std::fs::write(
            dir.join("palette.glsl"),
            "vec3 gradient_color(vec2 uv, float t) { return vec3(uv, 0.5 + 0.5 * sin(t)); }\n",
        )
        .unwrap();

        let main_path = dir.join("test.frag");
        let src = r#"#include "palette.glsl"

void mainImage(out vec4 fragColor, in vec2 fragCoord) {
    vec2 uv = fragCoord / iResolution.xy;
    fragColor = vec4(gradient_color(uv, iTime), 1.0);
}
"#;
        let wgsl = compile_to_wgsl(src, Some(&main_path), &[dir.clone()]).unwrap();
        assert!(wgsl.contains("fn fs_main("));
        assert!(wgsl.contains("fn vs_main("));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compiles_standalone_wgsl_fragment() {
        let src = r#"
@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    return vec4<f32>(in.uv, 0.5 + 0.5 * sin(uniforms.time), 1.0);
}
"#;
        let wgsl = compile_to_wgsl(src, Some(Path::new("test.wgsl")), &[]).unwrap();
        assert!(wgsl.contains("fn fs_main("));
        assert!(wgsl.contains("fn vs_main("));
    }
}
