#version 300 es

uniform int view_idx;
uniform bool separate_views;

out vec2 uv;

void main() {
    vec2 screen_uv = vec2(gl_VertexID & 1, gl_VertexID >> 1);
    gl_Position = vec4((screen_uv - 0.5f) * 2.f, 0, 1);
    uv = screen_uv;
    if (!separate_views) {
        uv.x = (uv.x + float(view_idx)) / 2.f;
    }
#ifdef DIRECT_OUTPUT
    // stream.wgsl does this flip for the staging textures
    gl_Position.y = -gl_Position.y;
#endif
}
