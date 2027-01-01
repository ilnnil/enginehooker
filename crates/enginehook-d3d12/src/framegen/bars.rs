//! The black bars of the title's cutscenes, on a made picture.
//!
//! The title draws them into its picture after the scene, and leaves out what
//! is behind them. The depth and the motion know nothing of them, so the model
//! moves the scene over them. How large they are is the title's to say
//! ([`super::About::bars`]): there the made picture is the title's own.

use windows::Win32::Graphics::Direct3D12::*;

use crate::present::transition;

/// The bars of a frame as shares of its height and of its width; 0 without.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Bars {
    /// Each of those at the top and at the bottom.
    pub upright: f32,
    /// Each of those at the left and at the right.
    pub across: f32,
}

impl Bars {
    /// The parts of a picture of `width` and `height` they cover: a pixel is
    /// covered when its middle is.
    fn parts(self, (width, height): (u32, u32)) -> impl Iterator<Item = D3D12_BOX> {
        let pixels = |share: f32, whole: u32| {
            if share > 0.0 && share < 0.5 { (share * whole as f32 - 0.5).ceil().max(0.0) as u32 } else { 0 }
        };
        let (rows, columns) = (pixels(self.upright, height), pixels(self.across, width));
        let part = |left, top, right, bottom| D3D12_BOX { left, top, front: 0, right, bottom, back: 1 };
        [
            part(0, 0, width, rows),
            part(0, height - rows, width, height),
            part(0, rows, columns, height - rows),
            part(width - columns, rows, width, height - rows),
        ]
        .into_iter()
        .filter(|part| part.left < part.right && part.top < part.bottom)
    }

    /// Records on `list` what puts them from `own`, the title's picture, onto
    /// `made`; both have `size` and are in the layout `COMMON`.
    ///
    /// # Safety
    /// `list` is open, and both stay until the card ran it.
    pub(crate) unsafe fn keep(self, list: &ID3D12GraphicsCommandList, own: &ID3D12Resource, made: &ID3D12Resource, size: (u32, u32)) {
        let mut parts = self.parts(size).peekable();
        if parts.peek().is_none() {
            return;
        }
        let (common, reads, writes) = (D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COPY_DEST);
        let place = |texture: &ID3D12Resource| D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: a borrowed pointer in a `ManuallyDrop` slot; the texture
            // outlives the call by contract.
            pResource: unsafe { std::mem::transmute_copy(texture) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
        };
        let (from, to) = (place(own), place(made));
        // SAFETY: by contract; every part is inside both textures.
        unsafe {
            list.ResourceBarrier(&[transition(own, common, reads), transition(made, common, writes)]);
            for part in parts {
                list.CopyTextureRegion(&to, part.left, part.top, 0, &from, Some(&part));
            }
            list.ResourceBarrier(&[transition(own, reads, common), transition(made, writes, common)]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::framegen::capture::texture;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};

    fn parts(upright: f32, across: f32, size: (u32, u32)) -> Vec<[u32; 4]> {
        Bars { upright, across }.parts(size).map(|p| [p.left, p.top, p.right, p.bottom]).collect()
    }

    #[test]
    fn the_parts_are_the_pixels_the_title_covers() {
        assert_eq!(parts(0.0, 0.0, (1920, 1080)), Vec::<[u32; 4]>::new());
        assert_eq!(parts(0.0407, 0.0, (1920, 1080)), [[0, 0, 1920, 44], [0, 1036, 1920, 1080]]);
        assert_eq!(parts(0.0, 0.125, (1920, 1080)), [[0, 0, 240, 1080], [1680, 0, 1920, 1080]]);
        assert_eq!(parts(0.1, 0.1, (100, 50)), [[0, 0, 100, 5], [0, 45, 100, 50], [0, 5, 10, 45], [90, 5, 100, 45]], "no pixel twice");
        // Half a pixel and less covers none; what is no bar is none.
        assert_eq!(parts(0.5 / 1080.0, 0.0, (1920, 1080)).len(), 0);
        for odd in [-0.1, 0.5, 1.0, f32::NAN, f32::INFINITY] {
            assert_eq!(parts(odd, odd, (1920, 1080)).len(), 0, "{odd}");
        }
    }

    #[test]
    fn a_made_picture_has_the_titles_bars_and_keeps_its_own_middle() {
        let device = &enginehook_contract::test_card::warp().device();
        let size = (16, 8);
        let target = |_| texture(device, size, DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET).unwrap();
        let pictures: [ID3D12Resource; 2] = std::array::from_fn(target);
        // SAFETY: plain creations, one list that ran before its results are
        // read, and a mapped read-back buffer.
        unsafe {
            let queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC::default()).unwrap();
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
            let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).unwrap();
            let heap = D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV, NumDescriptors: 1, ..Default::default() };
            let (common, lit) = (D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_RENDER_TARGET);
            let mut heaps: Vec<ID3D12DescriptorHeap> = Vec::new();
            for (picture, colour) in pictures.iter().zip([[1.0, 0.0, 0.0, 1.0], [0.0, 0.0, 1.0, 1.0]]) {
                let views: ID3D12DescriptorHeap = device.CreateDescriptorHeap(&heap).unwrap();
                let view = views.GetCPUDescriptorHandleForHeapStart();
                device.CreateRenderTargetView(picture, None, view);
                list.ResourceBarrier(&[transition(picture, common, lit)]);
                list.ClearRenderTargetView(view, &colour, None);
                list.ResourceBarrier(&[transition(picture, lit, common)]);
                heaps.push(views);
            }
            let [own, made] = &pictures;
            Bars { upright: 0.25, across: 0.125 }.keep(&list, own, made, size);
            list.ResourceBarrier(&[transition(made, common, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: 256 * 8,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                ..Default::default()
            };
            let readable = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() };
            let mut back: Option<ID3D12Resource> = None;
            device.CreateCommittedResource(&readable, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut back).unwrap();
            let back = back.unwrap();
            let from = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(made),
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
            list.Close().unwrap();
            queue.ExecuteCommandLists(&[Some(windows::core::Interface::cast::<ID3D12CommandList>(&list).unwrap())]);
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            queue.Signal(&fence, 1).unwrap();
            crate::fence::wait_raw(&fence, 1, 1, 10_000).unwrap();
            let mut at = std::ptr::null_mut();
            back.Map(0, None, Some(&mut at)).unwrap();
            for (x, y) in (0..8).flat_map(|y| (0..16).map(move |x| (x, y))) {
                let pixel = at.cast::<u8>().add(y * 256 + x * 4).cast::<[u8; 4]>().read();
                let bar = !(2..6).contains(&y) || !(2..14).contains(&x);
                assert_eq!(pixel, if bar { [255, 0, 0, 255] } else { [0, 0, 255, 255] }, "{x} {y}");
            }
        }
    }
}
