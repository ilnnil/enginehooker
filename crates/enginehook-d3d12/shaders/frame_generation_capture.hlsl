// Frame generation: a frame's depth and motion, copied where the title hands
// them to its upscaler (src/framegen/capture.rs).

Texture2D<float> depth : register(t0);
Texture2D<float2> motion : register(t1);
RWTexture2D<float> depth_copy : register(u0);
RWTexture2D<float2> motion_copy : register(u1);
[numthreads(8, 8, 1)]
void main(uint2 at : SV_DispatchThreadID) {
    depth_copy[at] = depth[at];
    motion_copy[at] = motion[at];
}
