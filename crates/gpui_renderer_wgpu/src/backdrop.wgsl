// Backdrop blur: the frame so far is halved twice, blurred across and down, and laid back under an element's rounded rect.
struct Params {
    bounds: vec4<f32>,
    clip: vec4<f32>,
    radii: vec4<f32>,
    viewport: vec2<f32>,
    direction: vec2<f32>,
    sigma: f32,
    opacity: f32,
    pad: vec2<f32>,
}

@group(0) @binding(0) var<uniform> p: Params;
@group(0) @binding(1) var t: texture_2d<f32>;
@group(0) @binding(2) var s: sampler;

struct Varying {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

@vertex
fn vs_full(@builtin(vertex_index) i: u32) -> Varying {
    let uv = vec2<f32>(f32(i & 1u), 0.5 * f32(i & 2u));
    return Varying(vec4<f32>(uv * vec2<f32>(2.0, -2.0) + vec2<f32>(-1.0, 1.0), 0.0, 1.0), uv);
}

@fragment
fn fs_blit(in: Varying) -> @location(0) vec4<f32> {
    return textureSampleLevel(t, s, in.uv, 0.0);
}

@fragment
fn fs_blur(in: Varying) -> @location(0) vec4<f32> {
    let step = p.direction / vec2<f32>(textureDimensions(t));
    let sigma = max(p.sigma, 0.0001);
    let reach = i32(ceil(sigma * 3.0));
    var sum = textureSampleLevel(t, s, in.uv, 0.0);
    var total = 1.0;
    for (var i = 1; i <= reach; i++) {
        let x = f32(i) / sigma;
        let w = exp(-0.5 * x * x);
        sum += w * (textureSampleLevel(t, s, in.uv + step * f32(i), 0.0) + textureSampleLevel(t, s, in.uv - step * f32(i), 0.0));
        total += 2.0 * w;
    }
    return sum / total;
}

// How much of this pixel the backdrop covers: its rounded rect, cut to the clip rect.
fn coverage(position: vec2<f32>) -> f32 {
    if (any(position < p.clip.xy) || any(position > p.clip.xy + p.clip.zw)) {
        return 0.0;
    }
    let half_size = p.bounds.zw * 0.5;
    let from_center = position - p.bounds.xy - half_size;
    let top = select(p.radii.y, p.radii.x, from_center.x < 0.0);
    let bottom = select(p.radii.z, p.radii.w, from_center.x < 0.0);
    let radius = select(bottom, top, from_center.y < 0.0);
    let q = abs(from_center) - half_size + radius;
    let distance = length(max(q, vec2<f32>(0.0))) + min(max(q.x, q.y), 0.0) - radius;
    return saturate(0.5 - distance) * p.opacity;
}

// Drawn twice, so the result is exactly mix(frame, blurred, coverage) on a see-through window too:
// first what is there is scaled by 1 - coverage, then the blur times coverage is added.
@fragment
fn fs_erase(in: Varying) -> @location(0) vec4<f32> {
    return vec4<f32>(0.0, 0.0, 0.0, coverage(in.position.xy));
}

@fragment
fn fs_add(in: Varying) -> @location(0) vec4<f32> {
    return textureSampleLevel(t, s, in.position.xy / p.viewport, 0.0) * coverage(in.position.xy);
}
