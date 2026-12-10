struct Varyings {
    float4 position : SV_Position;
    float3 color : COLOR0;
    noperspective float uv : TEXCOORD0;
    nointerpolation uint material : MATERIAL0;
};
cbuffer Frame : register(b0) { uint frame; }
Varyings reference_vs(uint id : SV_VertexID) {
    Varyings v;
    uint group = id / 6;
    uint corner = id % 3;
    float x[3] = {-0.8, -0.1, -0.45};
    float y[3] = {-0.7, -0.6, 0.7};
    float w[3] = {1.0, 2.0, 0.5};
    float z = 0.2 + group * 0.4;
    float shift = float(frame) * 0.125;
    v.position = float4((x[corner] + group * 0.8 + shift) * w[corner], y[corner] * w[corner], z * w[corner], w[corner]);
    if ((id / 3) % 2 != 0 || frame == 3) v.position = float4(-2, -2, -2, 1);
    v.color = float3(corner == 0, corner == 1, corner == 2);
    v.uv = float(corner) * 0.25;
    v.material = group + 1;
    return v;
}
float4 pixel(Varyings v) : SV_Target {
    return float4(v.color.r, v.color.g, v.uv, float(v.material) * 0.25 + v.position.z * 0.25);
}
