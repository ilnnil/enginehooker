use crate::file::{self, FileError};
use crate::layout;
use crate::menu::Tab;
use crate::model::{Applies, Field, FrameGeneration, Settings, Upscaler};

#[test]
fn a_saved_frame_generation_switch_only_applies_to_dlss() {
    let mut settings = file::parse("frame_generation = on\nupscaler = dlss").unwrap();
    for upscaler in Upscaler::ALL {
        settings.upscaler = upscaler;
        let saved = file::parse(&file::render(&settings)).unwrap();
        assert_eq!(saved.frame_generation, FrameGeneration::On);
        assert_eq!(saved.wants_frame_generation(), upscaler == Upscaler::Dlss);
    }
    settings.upscaler = Upscaler::Dlss;
    settings.frame_generation = FrameGeneration::Off;
    assert!(!settings.wants_frame_generation());
}

#[test]
fn frame_generation_is_a_next_launch_setting_off_by_default() {
    assert_eq!(Settings::default().frame_generation, FrameGeneration::Off);
    assert_eq!(Field::FrameGeneration.applies(), Applies::NextLaunch);
    assert!(!Field::FrameGeneration.of_the_title());
    assert!(Tab::Display.own_rows().contains(&Field::FrameGeneration));
    let mut settings = Settings::default();
    settings.step(Field::FrameGeneration, true);
    assert_eq!(settings.frame_generation, FrameGeneration::On);
    assert_eq!(layout::value_text(&settings, Field::FrameGeneration), "On (2x)");
    settings.step(Field::FrameGeneration, true);
    assert_eq!(settings.frame_generation, FrameGeneration::Fixed60);
    assert_eq!(layout::value_text(&settings, Field::FrameGeneration), "Fixed 60");
    let text = file::render(&settings);
    assert!(text.contains("frame_generation = fixed60"));
    assert_eq!(file::parse(&text).expect("round trip").frame_generation, FrameGeneration::Fixed60);
    assert_eq!(file::parse("frame_generation = on").unwrap().frame_generation, FrameGeneration::On);
    assert_eq!(file::parse("frame_generation = off").unwrap().frame_generation, FrameGeneration::Off);
    assert!(matches!(
        file::parse("frame_generation = 2x"),
        Err(FileError::BadValue { line: 1, ref key, .. }) if key == "frame_generation"
    ));
    settings.reset(Field::FrameGeneration);
    assert_eq!(settings.frame_generation, FrameGeneration::Off);
}
