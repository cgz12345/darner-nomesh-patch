#define PX 80
#define PY 45
#define CX 64
#define CY 36
#define RAYS 24
#define STEPS 20

cbuffer Params : register(b0) {
    uint width;
    uint height;
    float near_plane;
    float tan_y;
#ifdef USE_HISTORY
    row_major float4x4 current_to_previous;
    uint previous_width;
    uint previous_height;
    float previous_near;
    float previous_tan_y;
#endif
};

Texture2D<float> depth : register(t0);
StructuredBuffer<float4> cells : register(t1);
#ifdef USE_HISTORY
Texture2D<float> previous_depth : register(t2);
#endif
RWStructuredBuffer<float4> traced : register(u0);

float3 direction_at(int2 p) {
    p = clamp(p, int2(0, 0), int2(width, height) - 1);
    float z = min(near_plane / max(depth.Load(int3(p, 0)), 1e-7), 1000.0);
    float2 ndc = (float2(p) + 0.5) / float2(width, height) * 2.0 - 1.0;
    return float3(ndc.x * tan_y * float(width) / float(height) * z, -ndc.y * tan_y * z, z);
}

float3 normal_at(int2 p, float3 c) {
    float3 l = direction_at(p + int2(-1, 0));
    float3 r = direction_at(p + int2(1, 0));
    float3 u = direction_at(p + int2(0, -1));
    float3 d = direction_at(p + int2(0, 1));
    float3 dx = abs(l.z - c.z) < abs(r.z - c.z) ? c - l : r - c;
    float3 dy = abs(u.z - c.z) < abs(d.z - c.z) ? c - u : d - c;
    float3 n = normalize(cross(dy, dx) + float3(0, 0, -1e-9));
    return dot(n, c) > 0.0 ? -n : n;
}

float4 ray_hit(float3 origin, float3 ray, float first) {
    float prev_gap = -1e4;
    float t = first;
    [loop]
    for (uint k = 0; k < STEPS; ++k) {
        float3 q = origin + ray * t;
        if (q.z <= 0.01 || t >= 20.0) break;
        float2 uv = float2(q.x / (q.z * tan_y * float(width) / float(height)),
                          -q.y / (q.z * tan_y)) * 0.5 + 0.5;
        if (any(uv < 0.0) || any(uv >= 1.0)) break;
        int2 texel = min(int2(uv * float2(width, height)), int2(width, height) - 1);
        float z = direction_at(texel).z;
        float gap = q.z - z;
        float bias = 0.025 + 0.008 * q.z;
        float thickness = 0.10 + 0.025 * q.z;
        if (k > 0 && z < 400.0 && prev_gap < -bias && gap >= -bias && gap < thickness) {
            float2 hit_uv = (float2(texel) + 0.5) / float2(width, height);
#ifdef USE_HISTORY
            float3 old = mul(float4(direction_at(texel), 1.0), current_to_previous).xyz;
            if (old.z <= 0.01 || any(isnan(old)) || any(isinf(old))) return 0.0;
            float2 old_uv = float2(old.x / (old.z * previous_tan_y * float(previous_width) / float(previous_height)),
                                  -old.y / (old.z * previous_tan_y)) * 0.5 + 0.5;
            if (any(old_uv < 0.0) || any(old_uv >= 1.0)) return 0.0;
            int2 old_texel = min(int2(old_uv * float2(previous_width, previous_height)), int2(previous_width, previous_height)-1);
            float old_z = min(previous_near / max(previous_depth.Load(int3(old_texel,0)), 1e-7), 1000.0);
            if (abs(old_z - old.z) >= 0.05 + 0.035 * old.z) return 0.0;
            hit_uv = (float2(old_texel) + 0.5) / float2(previous_width, previous_height);
#endif
            uint2 cell = min(uint2(hit_uv * float2(CX, CY)), uint2(CX-1, CY-1));
            float3 rgb = cells[cell.y * CX + cell.x].rgb;
            rgb = any(isnan(rgb)) || any(isinf(rgb)) ? 0.0 : max(rgb, 0.0);
            return float4(rgb, 1.0);
        }
        if (gap > thickness) break;
        prev_gap = gap;
        t *= 1.35;
    }
    return 0.0;
}

[numthreads(8, 8, 1)]
void trace_lighting(uint3 id : SV_DispatchThreadID) {
    if (id.x >= PX || id.y >= PY) return;
    uint index = id.y * PX + id.x;
    int2 p = int2((float2(id.xy) + 0.5) / float2(PX, PY) * float2(width, height));
    float3 c = direction_at(p);
    if (c.z >= 400.0 || any(isnan(c)) || any(isinf(c))) {
        traced[index] = 0.0;
        return;
    }
    float3 n = normal_at(p, c);
    if (any(isnan(n)) || any(isinf(n))) {
        traced[index] = 0.0;
        return;
    }
    float3 axis = abs(n.y) > 0.9 ? float3(1, 0, 0) : float3(0, 1, 0);
    float3 tangent = normalize(cross(axis, n));
    float3 bitangent = cross(n, tangent);
    float3 origin = c + n * max(0.025, 0.006*c.z);
    float4 sum = 0.0;
    [loop]
    for (uint i = 0; i < RAYS; ++i) {
        float a = float(i) * 2.399963;
        float rr = (float(i) + 0.5) / float(RAYS);
        float s, co;
        sincos(a, s, co);
        float3 ray = sqrt(rr) * (co * tangent + s * bitangent) + sqrt(1 - rr) * n;
        sum += ray_hit(origin, ray, max(0.05, 0.015*c.z));
    }
    traced[index] = sum / float(RAYS);
}
