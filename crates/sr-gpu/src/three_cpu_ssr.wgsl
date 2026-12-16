// Binding 7 is the planar image while tracing and the signed light correction while resolving.
@group(0) @binding(7) var cpu_aux: texture_2d<f32>;

@fragment
fn fs_cpu_trace(i: SsrOut) -> @location(0) vec4<f32> {
    let full = vec2<i32>(sfr.screen.xy);
    let at = clamp(vec2<i32>(i.uv * sfr.screen.xy), vec2(0), full - 1);
    let zr = textureLoad(ssr_depth, at, 0);
    let nr = textureLoad(ssr_normal, at, 0);
    let miss = vec4(0.0);
    if (zr.x <= 0.0 || zr.y <= 1e-3 || nr.a > 0.6) { return miss; }
    let pos = vec2<f32>(at) + 0.5;
    let base = textureLoad(ssr_color, at, 0);
    // Only the radiance difference is undersampled. Base colour and coverage stay at native resolution.
    if (sfr.shell.y > 0.5) {
        let to_world = transpose(mat3x3<f32>(sfr.view[0].xyz, sfr.view[1].xyz, sfr.view[2].xyz));
        let view_p = s_view_pos(pos, zr.x);
        let world_y = sfr.eye.y + (to_world * view_p).y;
        let n = normalize(nr.xyz);
        if (abs(world_y - sfr.shell.z) < max(0.04, zr.x * 0.0012) && (to_world * n).y < -0.995) {
            let r = reflect(normalize(view_p), n);
            let sample = textureSampleLevel(cpu_aux, ssr_smp, i.uv, 0.0);
            var env = vec3(0.0);
            if (sfr.params2.z > 0.5) {
                env = s_env(to_world * r, nr.a * (sfr.params2.w - 1.0));
            }
            let weight = zr.y * (1.0 - smoothstep(0.3, 0.6, nr.a)) * base.a;
            return vec4((sample.rgb - sample.a * env) * weight, 0.0);
        }
    }
    // Fine, glossy detail needs more steps. Rougher lobes tolerate coarser marching.
    let glossy = nr.a < 0.32;
    let steps = select(24, 48, glossy);
    let ray = SsrOut(vec4(pos, 0.0, 1.0), i.uv);
    return vec4(s_trace(ray, steps, select(3, 5, glossy)).rgb - base.rgb, 0.0);
}

@fragment
fn fs_cpu_resolve(i: SsrOut) -> @location(0) vec4<f32> {
    let p = vec2<i32>(i.pos.xy);
    let base = textureLoad(ssr_color,p,0);
    let depth = textureLoad(ssr_depth,p,0).rg;
    if (depth.x <= 0.0 || depth.y <= 1e-3) { return base; }
    let nr = textureLoad(ssr_normal,p,0);
    if (nr.a > 0.6) { return base; }
    // Avoid carrying a floor reflection across a foreground silhouette.
    let dims = vec2<f32>(textureDimensions(cpu_aux));
    let centre = (floor(i.uv*dims)+0.5)/dims;
    let q = min(vec2<i32>(centre*sfr.screen.xy),vec2<i32>(sfr.screen.xy)-1);
    let dz = abs(textureLoad(ssr_depth,q,0).x-depth.x);
    if (dz > depth.x * 0.025 || dot(nr.xyz,textureLoad(ssr_normal,q,0).xyz) < 0.95) { return base; }
    let delta = textureSampleLevel(cpu_aux,ssr_smp,i.uv,0.0).rgb;
    return vec4(max(vec3(0.0),base.rgb+delta),base.a);
}
