// D3D11 port of vs_bg/fs_bg in shader.wgsl, drawn until the DX12 renderer is ready.
// Keep in sync with shader.wgsl, then run `python tools/compile_startup_bg.py`.

cbuffer Globals : register(b0) {
    float2 screen;
    float time;
    float focus;
    float4 cursor;
    float4 bg;
    float4 accent;
    float4 accent2;
    float ui_time;
    float3 _pad;
    float4 text_ratios;
    float4 text_contrast;
};

struct BgOut {
    float4 pos : SV_Position;
    float2 uv : TEXCOORD0;
};

BgOut vs_bg(uint i : SV_VertexID) {
    float2 uv = float2(float((i << 1u) & 2u), float(i & 2u));
    BgOut o;
    o.pos = float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    o.uv = uv;
    return o;
}

float hash(float2 p) {
    return frac(sin(dot(p, float2(12.9898, 78.233))) * 43758.5453);
}

float blob(float2 p, float2 c, float r) {
    float d = length(p - c);
    return exp(-d * d / (r * r));
}

float4 fs_bg(BgOut i) : SV_Target {
    float aspect = screen.x / screen.y;
    float2 p = float2(i.uv.x * aspect, i.uv.y);
    float t = time * 0.06;

    float3 col = bg.rgb;
    float b1 = blob(p, float2(aspect * (0.15 + 0.10 * sin(t * 1.3)), 0.05 + 0.08 * cos(t * 0.9)), 0.55);
    float b2 = blob(p, float2(aspect * (0.85 + 0.08 * cos(t * 1.1)), 0.95 + 0.06 * sin(t * 1.7)), 0.60);
    float b3 = blob(p, float2(aspect * (0.55 + 0.20 * sin(t * 0.7)), 0.50 + 0.20 * cos(t * 0.5)), 0.45);
    float k = lerp(0.55, 1.0, focus);
    col += accent.rgb * 0.075 * b1 * k;
    col += accent2.rgb * 0.065 * b2 * k;
    col += lerp(accent.rgb, accent2.rgb, 0.5) * 0.03 * b3 * k;

    // Halo that follows the smoothed cursor.
    float2 frag = i.uv * screen;
    float2 c = cursor.xy + cursor.zw * 0.5;
    float2 d = max(abs(frag - c) - cursor.zw * 0.5, float2(0.0, 0.0));
    col += accent.rgb * 0.04 * exp(-length(d) / 16.0) * focus;

    float2 v = i.uv - 0.5;
    col *= 1.0 - 0.35 * dot(v, v);
    col += (hash(frag + frac(time)) - 0.5) / 255.0;
    return float4(col, 1.0);
}
