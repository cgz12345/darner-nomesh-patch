#ifdef LARP_NO_RAY_TRACING
struct LarpMissQuery
{
    float tmax;
    void TraceRayInline(uint scene, uint flags, uint mask, RayDesc ray) { tmax = ray.TMax; }
    bool Proceed() { return false; }
    void Abort() {}
    void CommitNonOpaqueTriangleHit() {}
    uint CommittedStatus() { return 0u; }
    float CommittedRayT() { return tmax; }
    bool CommittedTriangleFrontFace() { return false; }
    float2 CommittedTriangleBarycentrics() { return float2(0.0f, 0.0f); }
    uint CommittedInstanceContributionToHitGroupIndex() { return 0u; }
    uint CommittedInstanceIndex() { return 0u; }
    uint CommittedGeometryIndex() { return 0u; }
    uint CommittedPrimitiveIndex() { return 0u; }
    uint CandidateGeometryIndex() { return 0u; }
    uint CandidateInstanceContributionToHitGroupIndex() { return 0u; }
    uint CandidateInstanceID() { return 0u; }
    uint CandidatePrimitiveIndex() { return 0u; }
    bool CandidateTriangleFrontFace() { return false; }
    float CandidateTriangleRayT() { return tmax; }
};
#define LARP_RAY_SCENE(name, slot) static const uint name = 0u
#define LARP_RAY_QUERY(flags) LarpMissQuery
#else
#define LARP_RAY_SCENE(name, slot) uniform RaytracingAccelerationStructure name : register(slot, space1)
#define LARP_RAY_QUERY(flags) RayQuery<flags>
#endif
