#version 300 es


precision highp float;

uniform sampler2D luma_tex;
uniform sampler2D chroma_tex;
uniform mat3 yuv_matrix;
uniform vec3 yuv_offset;
uniform vec2 chroma_offset;
#ifdef DIRECT_OUTPUT
uniform bool srgb_correction;
#endif

in vec2 uv;
out vec4 out_color;

void main() {
    vec3 yuv = vec3(texture(luma_tex, uv).r, texture(chroma_tex, uv + chroma_offset).rg) -
        yuv_offset;
    vec3 color = clamp(yuv_matrix * yuv, 0.0, 1.0);
#ifdef DIRECT_OUTPUT
    // Same as in stream.wgsl
    if (srgb_correction) {
        color = mix(
            pow((color + 0.055) / 1.055, vec3(2.4)),
            color / 12.92,
            lessThan(color, vec3(0.04045))
        );
    }
#endif
    out_color = vec4(color, 1.0);
}
