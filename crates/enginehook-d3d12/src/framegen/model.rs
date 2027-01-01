//! One DLSS frame generation feature: what it is made for and what it is told
//! of each picture.
//!
//! After Hustler's `upscaler/frames.rs` (GPL-3.0-or-later), itself after larp,
//! with its finding about the motion: NVIDIA's header has it "in [-1,1] range",
//! but the model puts things where they belong only when told in pixels.

use std::ffi::CStr;

use windows::Win32::Graphics::Direct3D12::{ID3D12GraphicsCommandList, ID3D12Resource};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;

use super::camera::{Camera, single};
use super::capture::Moved;
use crate::dlss::ngx::{FRAME_GENERATION, Ngx, Words};

/// What a feature is made for; another needs another feature.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct For {
    pub picture: (u32, u32),
    pub format: DXGI_FORMAT,
    /// The part of the depth and the motion that is the picture's.
    pub render: (u32, u32),
}

/// The pictures of one run. All in the state a compute shader reads, `into` in
/// the one it writes.
pub struct Pictures<'a> {
    pub newest: &'a ID3D12Resource,
    pub into: &'a ID3D12Resource,
    pub moved: &'a Moved,
    /// The picture is PQ-coded for an HDR10 screen.
    pub hdr: bool,
}

pub(super) struct Feature {
    made: usize,
    words: Words,
    /// Read when the feature runs: onto the picture and back, the lens (none),
    /// into the picture before and back.
    matrices: Box<[[[f32; 4]; 4]; 5]>,
}

impl Feature {
    pub(super) fn new(ngx: &Ngx, list: &ID3D12GraphicsCommandList, made_for: For) -> Result<Feature, u32> {
        let words = ngx.words()?;
        for (name, value) in [
            (c"CreationNodeMask", 1),
            (c"VisibilityNodeMask", 1),
            (c"Width", made_for.picture.0),
            (c"Height", made_for.picture.1),
            (c"DLSSG.BackbufferFormat", made_for.format.0 as u32),
            (c"DLSSG.InternalWidth", made_for.render.0),
            (c"DLSSG.InternalHeight", made_for.render.1),
            (c"DLSSG.DynamicResolution", 0),
        ] {
            words.number(name, value);
        }
        match ngx.make(list, FRAME_GENERATION, words) {
            Ok(made) => Ok(Feature { made, words, matrices: Box::default() }),
            Err(code) => {
                ngx.end(words);
                Err(code)
            }
        }
    }

    /// Records what makes the picture between `before` and now into
    /// [`Pictures::into`]. Without `before` the model begins anew, and what it
    /// writes is not to be shown.
    ///
    /// # Safety
    /// `list` is open, and all of `pictures` and this feature stay until the
    /// card ran it.
    pub(super) unsafe fn run(&mut self, ngx: &Ngx, list: &ID3D12GraphicsCommandList, pictures: &Pictures<'_>, before: Option<&Camera>) -> Result<(), u32> {
        self.tell(pictures, before);
        // SAFETY: by contract; the matrices are this feature's own.
        unsafe { ngx.run(list, self.made, self.words) }
    }

    fn tell(&mut self, pictures: &Pictures<'_>, before: Option<&Camera>) {
        const SAME: [[f32; 4]; 4] = [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [0.0, 0.0, 0.0, 1.0]];
        let (w, about) = (self.words, &pictures.moved.about);
        let camera = &about.camera;
        let (here, there) = (camera.ways(about.near_is_one), before.unwrap_or(camera).ways(about.near_is_one));
        *self.matrices = [single(&here.to_clip), single(&here.from_clip), SAME, single(&here.onto(&there)), single(&there.onto(&here))];
        let names = [c"DLSSG.CameraViewToClip", c"DLSSG.ClipToCameraView", c"DLSSG.ClipToLensClip", c"DLSSG.ClipToPrevClip", c"DLSSG.PrevClipToClip"];
        names.into_iter().zip(self.matrices.iter()).for_each(|(name, m)| w.place(name, m));
        w.resource(c"DLSSG.Backbuffer", Some(pictures.newest));
        w.resource(c"DLSSG.MVecs", Some(&pictures.moved.motion));
        w.resource(c"DLSSG.Depth", Some(&pictures.moved.depth));
        w.resource(c"DLSSG.OutputInterpolated", Some(pictures.into));
        // The interface is laid over what comes of it and is not in the
        // picture. Said each time: the core keeps what it was told last.
        for name in [c"DLSSG.HUDLess", c"DLSSG.UI", c"DLSSG.UIAlpha", c"DLSSG.BidirectionalDistortionField", c"DLSSG.OutputReal", c"DLSSG.OutputDisableInterpolation"] {
            w.resource(name, None);
        }
        let [right, up, back, at] = camera.axes;
        let ahead = back.map(|v| -v);
        let places: [([&CStr; 3], [f32; 4]); 4] = [
            ([c"DLSSG.CameraPosX", c"DLSSG.CameraPosY", c"DLSSG.CameraPosZ"], at),
            ([c"DLSSG.CameraUpX", c"DLSSG.CameraUpY", c"DLSSG.CameraUpZ"], up),
            ([c"DLSSG.CameraRightX", c"DLSSG.CameraRightY", c"DLSSG.CameraRightZ"], right),
            ([c"DLSSG.CameraFwdX", c"DLSSG.CameraFwdY", c"DLSSG.CameraFwdZ"], ahead),
        ];
        places.iter().flat_map(|(names, v)| names.iter().zip(v)).for_each(|(name, v)| w.real(name, *v));
        for (name, value) in [
            (c"DLSSG.JitterOffsetX", about.jitter[0]),
            (c"DLSSG.JitterOffsetY", about.jitter[1]),
            (c"DLSSG.MvecScaleX", about.motion_scale[0]),
            (c"DLSSG.MvecScaleY", about.motion_scale[1]),
            (c"DLSSG.CameraPinholeOffsetX", 0.0),
            (c"DLSSG.CameraPinholeOffsetY", 0.0),
            (c"DLSSG.CameraNear", camera.near.min(camera.far)),
            (c"DLSSG.CameraFar", camera.near.max(camera.far)),
            (c"DLSSG.CameraFOV", camera.angle.to_radians()),
            (c"DLSSG.CameraAspectRatio", camera.aspect),
        ] {
            w.real(name, value);
        }
        let (width, height) = about.render;
        for (name, value) in [
            (c"DLSSG.ColorBuffersHDR", pictures.hdr.into()),
            (c"DLSSG.DepthInverted", about.near_is_one.into()),
            // The title's motion has the camera's in it.
            (c"DLSSG.CameraMotionIncluded", 1),
            (c"DLSSG.NotRenderingGameFrames", 0),
            (c"DLSSG.OrthoProjection", 0),
            (c"DLSSG.MvecDilated", 0),
            (c"DLSSG.MvecJittered", about.motion_with_jitter.into()),
            (c"DLSSG.MenuDetectionEnabled", 0),
            (c"DLSSG.MVecsSubrectBaseX", 0),
            (c"DLSSG.MVecsSubrectBaseY", 0),
            (c"DLSSG.MVecsSubrectWidth", width),
            (c"DLSSG.MVecsSubrectHeight", height),
            (c"DLSSG.DepthSubrectBaseX", 0),
            (c"DLSSG.DepthSubrectBaseY", 0),
            (c"DLSSG.DepthSubrectWidth", width),
            (c"DLSSG.DepthSubrectHeight", height),
            (c"DLSSG.MultiFrameCount", 1),
            (c"DLSSG.MultiFrameIndex", 1),
            (c"DLSSG.Reset", before.is_none().into()),
        ] {
            w.number(name, value);
        }
    }

    /// # Safety
    /// The card is through with every list this was used in.
    pub(super) unsafe fn go(self, ngx: &Ngx) {
        // SAFETY: by contract; nobody has it any more.
        unsafe { ngx.release(self.made) };
        ngx.end(self.words);
    }
}
