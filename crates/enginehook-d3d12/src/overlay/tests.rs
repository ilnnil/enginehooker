//! The overlay's own parts: what a present costs is the adapter's test
//! (`title_settings::overlay_cost_tests`), the pictures are the panel's.

use super::MAX_IMAGES;

#[test]
fn every_back_buffer_has_its_place() {
    // A flip chain holds at most this many images.
    assert!(MAX_IMAGES >= 3 && MAX_IMAGES <= 16);
}

#[test]
fn the_clock_times_the_games_frames_and_marks_a_made_picture_before_one() {
    use super::{Clock, Image};
    use std::time::{Duration, Instant};
    let start = Instant::now();
    let mut clock = Clock::default();
    let mut at = |image, ms, hidden| clock.frame(image, start + Duration::from_millis(ms), || hidden).map(|f| (f.ms.round() as u32, f.made));
    assert_eq!(at(Image::Frame, 0, false), None, "nothing before it");
    assert_eq!(at(Image::Made, 17, false), None);
    assert_eq!(at(Image::Frame, 33, false), Some((33, true)));
    assert_eq!(at(Image::Frame, 66, false), Some((33, false)), "shown alone");
    // A loading frame leaves the whole gap to the next frame, hidden ones none.
    assert_eq!(at(Image::Loading, 80, false), None);
    assert_eq!(at(Image::Frame, 166, false), Some((100, false)));
    assert_eq!(at(Image::Made, 180, false), None);
    assert_eq!(at(Image::Frame, 199, true), None);
    assert_eq!(at(Image::Frame, 232, false), Some((33, false)), "the mark is used once");
}
