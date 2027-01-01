// Frame generation: the title's interface plane in the size it is shown in,
// with the sample the present takes (src/framegen/shrink.rs).

Texture2D<float4> plane : register(t0);
RWTexture2D<unorm float4> small : register(u0);
SamplerState linear_clamp : register(s0);
cbuffer Size : register(b0) { uint2 size; };
[numthreads(8, 8, 1)]
void main(uint2 at : SV_DispatchThreadID) {
    if (all(at < size)) {
        small[at] = plane.SampleLevel(linear_clamp, (at + 0.5) / size, 0);
    }
}
