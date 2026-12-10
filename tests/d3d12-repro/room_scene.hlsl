struct Varyings {
    float4 position : SV_Position;
    float3 color : COLOR0;
    noperspective float uv : TEXCOORD0;
    nointerpolation uint material : MATERIAL0;
};
ByteAddressBuffer vertices : register(t0, space3);
ByteAddressBuffer texels : register(t1, space3);
cbuffer Frame : register(b0) { uint frame; }

Varyings reference_vs(uint id : SV_VertexID) {
    Varyings v;
    uint addr = id * 36;
    v.position = asfloat(vertices.Load4(addr));
    v.color = asfloat(vertices.Load3(addr + 16));
    v.uv = asfloat(vertices.Load(addr + 28));
    v.material = vertices.Load(addr + 32);
    return v;
}

float3 surface_normal(uint material) {
    if (material == 1 || material == 7) return float3(0, 1, 0);
    if (material == 2 || material == 6 || material == 10) return float3(0, 0, -1);
    if (material == 3 || material == 8) return float3(1, 0, 0);
    if (material == 4 || material == 9) return float3(-1, 0, 0);
    return float3(0, -1, 0);
}

float3 texture_color(float3 p, uint material) {
    float2 uv = material == 1 || material == 5 || material == 7 ? p.xz :
                (material == 3 || material == 4 || material == 8 || material == 9 ? p.zy : p.xy);
    uint2 t = (uint2)floor(frac(uv * 0.75) * 16);
    uint packed = texels.Load((t.y * 16 + t.x) * 4);
    float3 base = float3(packed & 255u, (packed >> 8) & 255u, (packed >> 16) & 255u) / 255.0;
    if (material == 1) return base * float3(0.95, 0.86, 0.72);
    if (material >= 6 && material <= 9) return base * float3(0.52, 0.78, 0.91);
    return base * float3(0.74, 0.79, 0.85);
}

bool blocked(float3 p, float3 delta) {
    float3 safe = float3(abs(delta.x) < 1e-5 ? 1e-5 : delta.x,
                         abs(delta.y) < 1e-5 ? 1e-5 : delta.y,
                         abs(delta.z) < 1e-5 ? 1e-5 : delta.z);
    float3 a = (float3(-1.25, -1.6, 5.9) - p) / safe;
    float3 b = (float3(0.65, 0.35, 7.8) - p) / safe;
    float3 lo = min(a, b), hi = max(a, b);
    return max(max(lo.x, lo.y), lo.z) < min(min(min(hi.x, hi.y), hi.z), 0.999)
        && min(min(hi.x, hi.y), hi.z) > 0.001;
}

float4 pixel(Varyings v) : SV_Target {
    float3 p = v.color;
    if (v.material == 10) {
        float2 grid = frac((p.xy - float2(0.8, 0.3)) * float2(4, 6));
        float bright = grid.x > 0.13 && grid.y > 0.12 ? 1.0 : 0.20;
        return float4(float3(0.08, 0.65, 0.89) * bright, 1);
    }
    float3 normal = surface_normal(v.material);
    float3 light = float3(2.4 - float(frame % 5) * 0.95, 2.5, 5.0 + float(frame % 3) * 0.85);
    float3 delta = light - p;
    float distance2 = dot(delta, delta);
    float ndotl = max(dot(normal, normalize(delta)), 0);
    float visible = v.material >= 6 ? 1.0 : (blocked(p + normal * 0.005, delta) ? 0.10 : 1.0);
    float3 color = texture_color(p, v.material) * (0.13 + visible * ndotl * 10.0 / (distance2 + 5.0));
    return float4(saturate(color * (0.99 + 0.01 * v.uv)), 1);
}
