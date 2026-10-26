#version 300 es


precision highp float;

uniform sampler2D luma_tex;
uniform sampler2D chroma_tex;
uniform mat3 yuv_matrix;
uniform vec3 yuv_offset;
uniform vec2 chroma_offset;

in vec2 uv;
out vec4 out_color;

void main() {
    vec3 yuv = vec3(texture(luma_tex, uv).r, texture(chroma_tex, uv + chroma_offset).rg) -
        yuv_offset;
    out_color = vec4(clamp(yuv_matrix * yuv, 0.0, 1.0), 1.0);
}
