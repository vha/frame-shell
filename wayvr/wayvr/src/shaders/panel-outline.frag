#version 450

layout(location = 0) in vec2 in_uv;
layout(location = 0) out vec4 out_color;

layout(set = 0, binding = 0) uniform OutlineParams {
    // xy = panel size in meters, zw = full quad size in meters
    vec4 size_quad;
    // x = elapsed seconds, y = entrance (0..1), z = mode (0 ready, 1 move, 2 resize, 3 detach), w = activity (0..1)
    vec4 anim;
};

const float TAU = 6.28318530718;

float sd_round_box(vec2 p, vec2 b, float r) {
    vec2 q = abs(p) - b + vec2(r);
    return length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
}

void main() {
    vec2 panel_size = max(size_quad.xy, vec2(0.05));
    vec2 quad_size = max(size_quad.zw, panel_size);
    vec2 p = (in_uv - 0.5) * quad_size;

    float time = anim.x;
    float entry = clamp(anim.y, 0.0, 1.0);
    float mode = anim.z;
    float activity = clamp(anim.w, 0.0, 1.0);

    float ease = 1.0 - pow(1.0 - entry, 3.0);
    float scale_in = mix(0.972, 1.0, ease);
    vec2 half_panel = panel_size * 0.5 * scale_in;
    float min_dim = min(panel_size.x, panel_size.y);

    float corner_r = clamp(min_dim * 0.032, 0.010, 0.028);
    float d = sd_round_box(p, half_panel, corner_r);
    float aa = max(length(fwidth(p)), 0.0012);

    // Palette by interaction state
    vec3 base_col = vec3(0.26, 0.78, 1.00);
    vec3 hi_col = vec3(0.80, 0.97, 1.00);
    bool is_resize = mode >= 1.5 && mode < 2.5;
    bool is_detach = mode >= 2.5;
    if (mode >= 0.5 && mode < 1.5) {
        base_col = vec3(0.18, 0.88, 1.00);
        hi_col = vec3(0.86, 1.00, 1.00);
    } else if (is_resize) {
        base_col = vec3(1.00, 0.66, 0.20);
        hi_col = vec3(1.00, 0.94, 0.74);
    } else if (is_detach) {
        base_col = vec3(0.22, 0.92, 0.76);
        hi_col = vec3(0.82, 1.00, 0.95);
    }

    // Continuous clockwise perimeter arc-length coordinate (in meters, then normalized 0..1)
    float w = 2.0 * half_panel.x;
    float h = 2.0 * half_panel.y;
    float perim = 2.0 * (w + h);
    float perim_pos = 0.0;
    if (-p.y * half_panel.x >= abs(p.x) * half_panel.y) {
        perim_pos = half_panel.x + p.x;
    } else if (p.x * half_panel.y >= abs(p.y) * half_panel.x) {
        perim_pos = w + (half_panel.y + p.y);
    } else if (p.y * half_panel.x >= abs(p.x) * half_panel.y) {
        perim_pos = w + h + (half_panel.x - p.x);
    } else {
        perim_pos = 2.0 * w + h + (half_panel.y - p.y);
    }
    float u = fract(perim_pos / max(perim, 0.001));

    // Dual travelling light sweep + motion boost
    float idle_pulse = 0.5 + 0.5 * sin(time * 2.6);
    float w1 = pow(0.5 + 0.5 * cos((u - time * 0.24) * TAU), 5.0);
    float w2 = pow(0.5 + 0.5 * cos((u - time * 0.24 - 0.5) * TAU), 5.0);
    float act_wave = (0.5 + 0.5 * cos((u * 2.0 + time * 1.1) * TAU)) * activity;
    float shimmer = clamp(0.65 * max(w1, w2) + 0.45 * act_wave, 0.0, 1.0);

    // Core crisp rounded frame just outside the panel edge
    float stroke_half = clamp(min_dim * 0.0032, 0.0022, 0.0042) * mix(1.0, 1.25, activity);
    float border_core = 1.0 - smoothstep(stroke_half - aa, stroke_half + aa, abs(d - stroke_half * 0.8));
    if (is_detach) {
        float dash = smoothstep(-0.15, 0.2, sin(perim_pos * 28.0 - time * 5.0));
        border_core *= mix(0.28, 1.0, dash);
    }

    // Soft outer halo and subtle inner edge rim (strictly masked per side)
    float outside_mask = smoothstep(-aa, aa, d);
    float inside_mask = 1.0 - outside_mask;

    float halo_w = clamp(min_dim * 0.032, 0.018, 0.042);
    float outer = max(d, 0.0);
    float glow = outside_mask
        * exp(-outer / (halo_w * 0.36))
        * smoothstep(halo_w, 0.0, outer);
    glow *= mix(0.28, 0.42, idle_pulse) + 0.25 * shimmer + 0.22 * activity;

    float inner = max(-d, 0.0);
    float inner_rim = inside_mask
        * exp(-inner / (halo_w * 0.10))
        * smoothstep(halo_w * 0.24, 0.0, inner)
        * (0.08 + 0.05 * shimmer);

    float preview_fill = 0.0;
    if (is_detach) {
        preview_fill = inside_mask * (0.04 + 0.02 * idle_pulse);
    }

    // Accent corner brackets offset outside the corners
    float bracket_offset = clamp(min_dim * 0.010, 0.007, 0.014);
    if (is_resize) {
        bracket_offset += (0.0035 + 0.003 * sin(time * 5.5)) * (0.5 + 0.5 * activity);
    }
    float d_bracket = d - bracket_offset;
    float bracket_line = 1.0 - smoothstep(stroke_half * 0.85 - aa, stroke_half * 0.85 + aa, abs(d_bracket));
    float bracket_len = clamp(min_dim * 0.11, 0.045, 0.11);
    vec2 corner_dist = abs(p) - (half_panel - vec2(bracket_len));
    float corner_mask = smoothstep(-aa, aa * 2.0, corner_dist.x)
        * smoothstep(-aa, aa * 2.0, corner_dist.y);
    float corners = bracket_line * corner_mask
        * mix(0.82, 1.0, 0.5 * idle_pulse + 0.5 * activity);

    float flash = (1.0 - ease) * 0.35 * border_core;
    float total_alpha = clamp(
        (border_core * (0.85 + 0.15 * shimmer) + glow + inner_rim + corners + preview_fill + flash) * ease,
        0.0,
        1.0
    );
    vec3 col = mix(
        base_col,
        hi_col,
        clamp(shimmer * 0.55 + border_core * 0.25 + corners * 0.45 + flash, 0.0, 1.0)
    );

    // Premultiplied alpha for OpenXR BLEND_TEXTURE_SOURCE_ALPHA
    out_color = vec4(col * total_alpha, total_alpha);
}
