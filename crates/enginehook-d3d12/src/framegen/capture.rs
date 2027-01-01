//! Copies of a frame's depth and motion, taken where the title hands them to
//! its upscaler.
//!
//! Until the frame is presented the title may draw others into them. The copy
//! is a compute shader, not a copy command: at that point the title has both in
//! the layout shaders read, and no barrier of ours touches its resources. The
//! list is the title's own, on the direct queue; the present's list, which reads
//! the copies, runs behind it on the same queue. So the sets are written in
//! turn, and no CPU wait guards them.

use std::collections::VecDeque;
use std::sync::Arc;

use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use super::bars::Bars;
use super::camera::Camera;
use crate::error::{Error, Result, Step, hr};
use crate::present::transition;

/// What the title told its upscaler of a frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct About {
    /// The frame's token ([`crate::console::device::frame_token`]).
    pub token: u64,
    /// What was before has nothing to do with it.
    pub reset: bool,
    pub render: (u32, u32),
    /// Pixels of the render size.
    pub jitter: [f32; 2],
    /// What makes the motion's numbers pixels of the render size.
    pub motion_scale: [f32; 2],
    /// The jitter is in the motion.
    pub motion_with_jitter: bool,
    pub near_is_one: bool,
    pub camera: Camera,
    /// The black bars the title draws over the scene.
    pub bars: Bars,
}

/// A frame's copies, in `COMMON` between lists.
pub struct Moved {
    pub depth: ID3D12Resource,
    pub motion: ID3D12Resource,
    pub about: About,
}

/// Sets of copies written in turn: the frame that is recorded, the one that is
/// presented and one between.
const SETS: usize = 3;
/// Descriptor tables written in turn. The CPU writes them, so they outlast every
/// frame the title may have under way.
const TABLES: usize = 16;
/// The title's own frame history: a list older than this has run.
const FRAMES: u64 = 16;
const VIEWS: u32 = 4;

static CODE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/frame_generation_capture.dxil"));

fn refuse(shape: &'static str) -> Error {
    Error::Unsupported { step: Step::Pipeline, shape }
}

/// How a shader reads a depth of `format`; `None`: not a known depth.
pub(crate) fn depth_view(format: DXGI_FORMAT) -> Option<DXGI_FORMAT> {
    Some(match format {
        DXGI_FORMAT_R32G8X24_TYPELESS | DXGI_FORMAT_D32_FLOAT_S8X24_UINT | DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS => DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS,
        DXGI_FORMAT_R32_TYPELESS | DXGI_FORMAT_D32_FLOAT | DXGI_FORMAT_R32_FLOAT => DXGI_FORMAT_R32_FLOAT,
        DXGI_FORMAT_R24G8_TYPELESS | DXGI_FORMAT_D24_UNORM_S8_UINT | DXGI_FORMAT_R24_UNORM_X8_TYPELESS => DXGI_FORMAT_R24_UNORM_X8_TYPELESS,
        DXGI_FORMAT_R16_TYPELESS | DXGI_FORMAT_D16_UNORM | DXGI_FORMAT_R16_UNORM => DXGI_FORMAT_R16_UNORM,
        _ => return None,
    })
}

/// How a shader reads a motion of `format`; `None`: not a known motion.
pub(super) fn motion_view(format: DXGI_FORMAT) -> Option<DXGI_FORMAT> {
    match format {
        DXGI_FORMAT_R16G16_TYPELESS | DXGI_FORMAT_R16G16_FLOAT => Some(DXGI_FORMAT_R16G16_FLOAT),
        DXGI_FORMAT_R32G32_TYPELESS | DXGI_FORMAT_R32G32_FLOAT => Some(DXGI_FORMAT_R32G32_FLOAT),
        DXGI_FORMAT_R16G16B16A16_TYPELESS | DXGI_FORMAT_R16G16B16A16_FLOAT => Some(DXGI_FORMAT_R16G16B16A16_FLOAT),
        _ => None,
    }
}

struct Set {
    depth: ID3D12Resource,
    motion: ID3D12Resource,
}

pub(super) struct Capture {
    device: ID3D12Device,
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
    heap: ID3D12DescriptorHeap,
    step: u32,
    table: usize,
    size: (u32, u32),
    sets: Vec<Arc<Set>>,
    turn: usize,
    /// Sets of another size, with the token of the frame that left them.
    old: VecDeque<(u64, Vec<Arc<Set>>)>,
    /// Frames copied and not presented yet.
    pending: VecDeque<Moved>,
    restart: bool,
}

/// A texture of ours in the default heap, in `COMMON`.
pub(crate) fn texture(device: &ID3D12Device, (width, height): (u32, u32), format: DXGI_FORMAT, flags: D3D12_RESOURCE_FLAGS) -> Result<ID3D12Resource> {
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: width.into(),
        Height: height,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Flags: flags,
        ..Default::default()
    };
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: a live device and complete descriptions; the out slot is ours.
    hr(Step::CommittedResource, unsafe {
        device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut made)
    })?;
    made.ok_or_else(|| refuse("frame-generation-texture"))
}

fn root_signature(device: &ID3D12Device) -> Result<ID3D12RootSignature> {
    let range = |kind, at| D3D12_DESCRIPTOR_RANGE {
        RangeType: kind,
        NumDescriptors: 2,
        BaseShaderRegister: 0,
        RegisterSpace: 0,
        OffsetInDescriptorsFromTableStart: at,
    };
    let ranges = [range(D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 0), range(D3D12_DESCRIPTOR_RANGE_TYPE_UAV, 2)];
    let parameter = D3D12_ROOT_PARAMETER {
        ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
        Anonymous: D3D12_ROOT_PARAMETER_0 {
            DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE { NumDescriptorRanges: ranges.len() as u32, pDescriptorRanges: ranges.as_ptr() },
        },
        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
    };
    let desc = D3D12_ROOT_SIGNATURE_DESC { NumParameters: 1, pParameters: &parameter, ..Default::default() };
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

impl Capture {
    pub(super) fn new(device: &ID3D12Device) -> Result<Capture> {
        let root = root_signature(device)?;
        let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
            // SAFETY: a borrowed pointer in a `ManuallyDrop` slot; `root`
            // outlives the call.
            pRootSignature: unsafe { std::mem::transmute_copy(&root) },
            CS: D3D12_SHADER_BYTECODE { pShaderBytecode: CODE.as_ptr().cast(), BytecodeLength: CODE.len() },
            ..Default::default()
        };
        // SAFETY: a live device; every pointer is borrowed for the call.
        let pso = hr(Step::Pipeline, unsafe { device.CreateComputePipelineState(&desc) })?;
        let heap = D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            NumDescriptors: VIEWS * TABLES as u32,
            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
            NodeMask: 0,
        };
        // SAFETY: a live device and a complete description.
        let heap: ID3D12DescriptorHeap = hr(Step::DescriptorHeap, unsafe { device.CreateDescriptorHeap(&heap) })?;
        // SAFETY: a live device.
        let step = unsafe { device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) };
        Ok(Capture {
            device: device.clone(),
            root,
            pso,
            heap,
            step,
            table: 0,
            size: (0, 0),
            sets: Vec::new(),
            turn: 0,
            old: VecDeque::new(),
            pending: VecDeque::new(),
            restart: true,
        })
    }

    /// The set whose turn it is, for copies of `size`.
    fn set(&mut self, size: (u32, u32), token: u64) -> Result<Arc<Set>> {
        while self.old.pop_front_if(|(left, _)| *left + FRAMES < token).is_some() {}
        if self.size != size {
            let sets = std::mem::take(&mut self.sets);
            if !sets.is_empty() {
                self.old.push_back((token, sets));
            }
            (self.size, self.turn) = (size, 0);
            for _ in 0..SETS {
                let one = |format| texture(&self.device, size, format, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
                self.sets.push(Arc::new(Set { depth: one(DXGI_FORMAT_R32_FLOAT)?, motion: one(DXGI_FORMAT_R16G16_FLOAT)? }));
            }
        }
        self.turn = (self.turn + 1) % SETS;
        self.sets.get(self.turn).cloned().ok_or_else(|| refuse("frame-generation-texture"))
    }

    /// Records the copies of `depth` and `motion` on `list`.
    ///
    /// # Safety
    /// `list` is the title's open native list, both resources are in a layout a
    /// compute shader reads and stay until it ran; the caller has the title's
    /// own heaps bound again afterwards.
    pub(super) unsafe fn copy(&mut self, list: &ID3D12GraphicsCommandList, depth: &ID3D12Resource, motion: &ID3D12Resource, about: About) -> Result<()> {
        // SAFETY: live resources.
        let (depth_desc, motion_desc) = unsafe { (depth.GetDesc(), motion.GetDesc()) };
        let depth_format = depth_view(depth_desc.Format).ok_or_else(|| refuse("frame-generation-depth-format"))?;
        let motion_format = motion_view(motion_desc.Format).ok_or_else(|| refuse("frame-generation-motion-format"))?;
        let (width, height) = about.render;
        let holds = |desc: &D3D12_RESOURCE_DESC| desc.Width >= width.into() && desc.Height >= height && desc.SampleDesc.Count == 1;
        if width == 0 || height == 0 || !holds(&depth_desc) || !holds(&motion_desc) {
            return Err(refuse("frame-generation-input-size"));
        }
        let set = self.set(about.render, about.token)?;
        self.table = (self.table + 1) % TABLES;
        let first = self.table as u32 * VIEWS;
        let read = |format| D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: format,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1, PlaneSlice: 0, ResourceMinLODClamp: 0.0 },
            },
        };
        let ours = [&set.depth, &set.motion];
        // SAFETY: live objects; every slot is inside the heap, in a table no
        // list still under way reads (`TABLES`).
        unsafe {
            let start = self.heap.GetCPUDescriptorHandleForHeapStart().ptr;
            let slot = |n: u32| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start + ((first + n) * self.step) as usize };
            self.device.CreateShaderResourceView(depth, Some(&read(depth_format)), slot(0));
            self.device.CreateShaderResourceView(motion, Some(&read(motion_format)), slot(1));
            self.device.CreateUnorderedAccessView(&set.depth, None, None, slot(2));
            self.device.CreateUnorderedAccessView(&set.motion, None, None, slot(3));
            let table = D3D12_GPU_DESCRIPTOR_HANDLE { ptr: self.heap.GetGPUDescriptorHandleForHeapStart().ptr + u64::from(first * self.step) };
            list.ResourceBarrier(&ours.map(|t| transition(t, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)));
            list.SetDescriptorHeaps(&[Some(self.heap.clone())]);
            list.SetComputeRootSignature(&self.root);
            list.SetPipelineState(&self.pso);
            list.SetComputeRootDescriptorTable(0, table);
            list.Dispatch(width.div_ceil(8), height.div_ceil(8), 1);
            list.ResourceBarrier(&ours.map(|t| transition(t, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COMMON)));
        }
        if self.pending.len() >= SETS {
            self.pending.pop_front();
        }
        self.pending.push_back(Moved { depth: set.depth.clone(), motion: set.motion.clone(), about });
        Ok(())
    }

    pub(super) fn restart(&mut self) {
        self.pending.clear();
        self.restart = true;
    }

    /// Drops every copy; the next one makes its textures again. The card is
    /// through with them, but for those a present still holds itself.
    pub(super) fn let_go(&mut self) {
        self.restart();
        self.old.clear();
        self.sets.clear();
        self.size = (0, 0);
    }

    /// The copies of the frame `token`. Those of frames before it are over.
    pub(super) fn take(&mut self, token: u64) -> Option<Moved> {
        while self.pending.pop_front_if(|moved| moved.about.token < token).is_some() {}
        let mut moved = self.pending.pop_front_if(|moved| moved.about.token == token)?;
        moved.about.reset |= std::mem::take(&mut self.restart);
        Some(moved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::framegen::camera::tests::camera;

    fn about(token: u64, render: (u32, u32)) -> About {
        About {
            token,
            reset: false,
            render,
            jitter: [0.0; 2],
            motion_scale: [1.0; 2],
            motion_with_jitter: false,
            near_is_one: true,
            camera: camera(),
            bars: Bars::default(),
        }
    }

    fn shape(error: Error) -> &'static str {
        match error {
            Error::Unsupported { shape, .. } => shape,
            other => panic!("not a named refusal: {other:?}"),
        }
    }

    #[test]
    fn a_frame_gets_its_own_copies_and_an_unknown_input_is_named() {
        let device = &enginehook_contract::test_card::warp().device();
        let mut capture = Capture::new(device).expect("the copying shader");
        // SAFETY: plain creations on a live device.
        let (_allocator, list) = unsafe {
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
            let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).unwrap();
            (allocator, list)
        };
        let make = |size, format| texture(device, size, format, D3D12_RESOURCE_FLAG_NONE).unwrap();
        let (depth, motion) = (make((64, 32), DXGI_FORMAT_R32_TYPELESS), make((64, 32), DXGI_FORMAT_R16G16_FLOAT));
        let mut copy = |depth: &ID3D12Resource, motion: &ID3D12Resource, about| {
            // SAFETY: an open list of the test's; it is never executed.
            unsafe { capture.copy(&list, depth, motion, about) }.map_err(shape)
        };
        for token in [5, 6] {
            assert_eq!(copy(&depth, &motion, about(token, (60, 30))), Ok(()));
        }
        assert_eq!(copy(&depth, &make((64, 32), DXGI_FORMAT_R8G8B8A8_UNORM), about(7, (60, 30))), Err("frame-generation-motion-format"));
        assert_eq!(copy(&motion, &motion, about(7, (60, 30))), Err("frame-generation-depth-format"));
        assert_eq!(copy(&depth, &motion, about(7, (65, 30))), Err("frame-generation-input-size"));
        // Each present takes its own frame's, once; a present in between has none.
        assert!(capture.take(4).is_none());
        assert_eq!(capture.take(5).map(|m| (m.about.token, m.about.reset)), Some((5, true)));
        assert!(capture.take(5).is_none());
        assert!(capture.take(7).is_none(), "frame 6 was never presented");
        assert!(capture.pending.is_empty());
        // SAFETY: the same open list and inputs as above.
        unsafe {
            for token in [8, 9] {
                capture.copy(&list, &depth, &motion, about(token, (60, 30))).unwrap();
            }
            assert!(!capture.take(8).unwrap().about.reset);
            capture.restart();
            assert!(capture.take(9).is_none());
            capture.copy(&list, &depth, &motion, about(10, (60, 30))).unwrap();
            assert!(capture.take(10).unwrap().about.reset);
            capture.let_go();
            assert!(capture.sets.is_empty() && capture.take(10).is_none());
            capture.copy(&list, &depth, &motion, about(11, (60, 30))).unwrap();
            assert!(capture.take(11).unwrap().about.reset, "made again");
        }
        // SAFETY: an open list.
        unsafe { list.Close() }.expect("the copies are recorded without an error");
    }

    #[test]
    fn copies_of_another_size_keep_the_old_ones_until_their_lists_ran() {
        let mut capture = Capture::new(&enginehook_contract::test_card::warp().device()).expect("the copying shader");
        capture.set((64, 32), 10).unwrap();
        capture.set((32, 32), 11).unwrap();
        assert_eq!((capture.old.len(), capture.sets.len()), (1, SETS));
        capture.set((32, 32), 11 + FRAMES).unwrap();
        assert_eq!(capture.old.len(), 1);
        capture.set((32, 32), 12 + FRAMES).unwrap();
        assert!(capture.old.is_empty());
    }
}
