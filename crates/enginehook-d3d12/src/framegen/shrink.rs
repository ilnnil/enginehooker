//! The title's interface plane, kept at the size it is shown in.
//!
//! The title draws its interface at 3840x2160 whatever the output is: 33 MB for
//! each copy that waits for its picture. The present scales it to the output with
//! one bilinear sample a pixel ([`crate::present::compose`]); taken with the same
//! sample while it is copied, the picture on the screen is the same and the copy
//! is as small as the output.

use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM;

use crate::error::{Error, Result, Step, hr};

static CODE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/frame_generation_shrink.dxil"));

fn refuse(shape: &'static str) -> Error {
    Error::Unsupported { step: Step::Pipeline, shape }
}

/// The size a plane of `plane` is kept in for an output of `output`: never a
/// larger one.
pub(crate) fn kept(plane: (u32, u32), output: (u32, u32)) -> (u32, u32) {
    if plane.0 > output.0 && plane.1 > output.1 { output } else { plane }
}

/// The pass, with one descriptor table for each list that may be under way.
pub(crate) struct Shrink {
    device: ID3D12Device,
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
    heap: ID3D12DescriptorHeap,
    step: u32,
    tables: u32,
}

fn root_signature(device: &ID3D12Device) -> Result<ID3D12RootSignature> {
    let range = |kind, at| D3D12_DESCRIPTOR_RANGE {
        RangeType: kind,
        NumDescriptors: 1,
        BaseShaderRegister: 0,
        RegisterSpace: 0,
        OffsetInDescriptorsFromTableStart: at,
    };
    let ranges = [range(D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 0), range(D3D12_DESCRIPTOR_RANGE_TYPE_UAV, 1)];
    let parameters = [
        D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE { NumDescriptorRanges: ranges.len() as u32, pDescriptorRanges: ranges.as_ptr() },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        },
        D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            Anonymous: D3D12_ROOT_PARAMETER_0 { Constants: D3D12_ROOT_CONSTANTS { ShaderRegister: 0, RegisterSpace: 0, Num32BitValues: 2 } },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        },
    ];
    // As the compose's own sampler.
    let sampler = D3D12_STATIC_SAMPLER_DESC {
        Filter: D3D12_FILTER_MIN_MAG_MIP_LINEAR,
        AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        MaxAnisotropy: 1,
        ComparisonFunc: D3D12_COMPARISON_FUNC_NEVER,
        MaxLOD: f32::MAX,
        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        ..Default::default()
    };
    let desc = D3D12_ROOT_SIGNATURE_DESC {
        NumParameters: parameters.len() as u32,
        pParameters: parameters.as_ptr(),
        NumStaticSamplers: 1,
        pStaticSamplers: &sampler,
        ..Default::default()
    };
    let mut blob: Option<ID3DBlob> = None;
    // SAFETY: `desc` and what it names live for the call.
    unsafe { D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1_0, &mut blob, None) }
        .map_err(|_| refuse("frame-generation-root-signature"))?;
    let blob = blob.ok_or_else(|| refuse("frame-generation-root-signature"))?;
    // SAFETY: the blob is alive for the borrow, the device live.
    unsafe {
        let bytes = std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
        hr(Step::RootSignature, device.CreateRootSignature(0, bytes))
    }
}

impl Shrink {
    pub(crate) fn new(device: &ID3D12Device, tables: u32) -> Result<Shrink> {
        let root = root_signature(device)?;
        let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
            // SAFETY: a borrowed pointer in a `ManuallyDrop` slot; `root`
            // outlives the call.
            pRootSignature: unsafe { std::mem::transmute_copy(&root) },
            CS: D3D12_SHADER_BYTECODE { pShaderBytecode: CODE.as_ptr().cast(), BytecodeLength: CODE.len() },
            ..Default::default()
        };
        let heap = D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            NumDescriptors: 2 * tables,
            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
            NodeMask: 0,
        };
        // SAFETY: a live device and complete descriptions.
        unsafe {
            let pso = hr(Step::Pipeline, device.CreateComputePipelineState(&desc))?;
            let heap: ID3D12DescriptorHeap = hr(Step::DescriptorHeap, device.CreateDescriptorHeap(&heap))?;
            let step = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
            Ok(Shrink { device: device.clone(), root, pso, heap, step, tables })
        }
    }

    /// Records `plane` into `small`, which is `size` large.
    ///
    /// # Safety
    /// `list` records and no list under way uses `table`; `plane` is readable by
    /// a compute shader and `small` writable, both until the card ran the list.
    pub(crate) unsafe fn record(&self, list: &ID3D12GraphicsCommandList, table: u32, plane: &ID3D12Resource, small: &ID3D12Resource, size: (u32, u32)) -> Result<()> {
        if table >= self.tables {
            return Err(refuse("frame-generation-table"));
        }
        let view = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1, PlaneSlice: 0, ResourceMinLODClamp: 0.0 },
            },
        };
        let first = 2 * table;
        // SAFETY: by contract; both slots are inside the heap.
        unsafe {
            let start = self.heap.GetCPUDescriptorHandleForHeapStart().ptr;
            let slot = |n: u32| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start + ((first + n) * self.step) as usize };
            self.device.CreateShaderResourceView(plane, Some(&view), slot(0));
            self.device.CreateUnorderedAccessView(small, None, None, slot(1));
            list.SetDescriptorHeaps(&[Some(self.heap.clone())]);
            list.SetComputeRootSignature(&self.root);
            list.SetPipelineState(&self.pso);
            list.SetComputeRootDescriptorTable(0, D3D12_GPU_DESCRIPTOR_HANDLE { ptr: self.heap.GetGPUDescriptorHandleForHeapStart().ptr + u64::from(first * self.step) });
            let constants = [size.0, size.1];
            list.SetComputeRoot32BitConstants(1, 2, constants.as_ptr().cast(), 0);
            list.Dispatch(size.0.div_ceil(8), size.1.div_ceil(8), 1);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::framegen::capture::texture;
    use crate::present::transition;

    #[test]
    fn a_plane_is_kept_no_larger_than_the_output_and_never_grown() {
        assert_eq!(kept((3840, 2160), (1920, 1080)), (1920, 1080));
        assert_eq!(kept((3840, 2160), (3840, 2160)), (3840, 2160));
        assert_eq!(kept((1920, 1080), (2560, 1440)), (1920, 1080));
        assert_eq!(kept((3840, 2160), (5120, 1440)), (3840, 2160), "another shape stays as it is");
    }

    /// Four texels of a plane twice as large become their mean, with the alpha.
    #[test]
    fn the_smaller_plane_is_the_sample_the_present_takes() {
        let device = &enginehook_contract::test_card::warp().device();
        let shrink = Shrink::new(device, 1).expect("the pass");
        let plane = texture(device, (32, 16), DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET).unwrap();
        let small = texture(device, (16, 8), DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS).unwrap();
        // SAFETY: plain creations, one list that ran before its results are
        // read, and a mapped read-back buffer.
        unsafe {
            let queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC::default()).unwrap();
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
            let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).unwrap();
            let rtvs: ID3D12DescriptorHeap =
                device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV, NumDescriptors: 1, ..Default::default() }).unwrap();
            let rtv = rtvs.GetCPUDescriptorHandleForHeapStart();
            device.CreateRenderTargetView(&plane, None, rtv);
            let (common, target, read) = (D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE);
            list.ResourceBarrier(&[transition(&plane, common, target)]);
            // The left half: every other column lit at alpha 1, the rest clear.
            list.ClearRenderTargetView(rtv, &[0.0; 4], None);
            let columns: Vec<_> = (0..16).step_by(2).map(|x| windows::Win32::Foundation::RECT { left: x, top: 0, right: x + 1, bottom: 16 }).collect();
            list.ClearRenderTargetView(rtv, &[1.0, 0.0, 0.0, 1.0], Some(&columns));
            list.ResourceBarrier(&[transition(&plane, target, read), transition(&small, common, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
            shrink.record(&list, 0, &plane, &small, (16, 8)).unwrap();
            assert!(shrink.record(&list, 1, &plane, &small, (16, 8)).is_err(), "a table it does not have");
            list.ResourceBarrier(&[transition(&small, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: 256 * 8,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                ..Default::default()
            };
            let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() };
            let mut back: Option<ID3D12Resource> = None;
            device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut back).unwrap();
            let back = back.unwrap();
            let from = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&small),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            let footprint = D3D12_SUBRESOURCE_FOOTPRINT { Format: DXGI_FORMAT_R8G8B8A8_UNORM, Width: 16, Height: 8, Depth: 1, RowPitch: 256 };
            let to = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&back),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT { Offset: 0, Footprint: footprint } },
            };
            list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
            std::mem::forget((from.pResource, to.pResource));
            list.Close().unwrap();
            queue.ExecuteCommandLists(&[Some(windows::core::Interface::cast::<ID3D12CommandList>(&list).unwrap())]);
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            queue.Signal(&fence, 1).unwrap();
            crate::fence::wait_raw(&fence, 1, 1, 10_000).unwrap();
            let mut at = std::ptr::null_mut();
            back.Map(0, None, Some(&mut at)).unwrap();
            let pixel = |x: usize, y: usize| at.cast::<u8>().add(y * 256 + x * 4).cast::<[u8; 4]>().read();
            for (x, y) in [(0, 0), (7, 7), (3, 4)] {
                let [r, g, b, a] = pixel(x, y);
                assert!((127..=128).contains(&r) && (127..=128).contains(&a) && (g, b) == (0, 0), "{x} {y}: {:?}", [r, g, b, a]);
            }
            assert_eq!([pixel(8, 0), pixel(15, 7)], [[0; 4]; 2]);
        }
    }
}
