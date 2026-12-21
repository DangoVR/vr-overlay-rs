use std::{
    path::Path,
    process::Command,
    time::{Duration, SystemTime},
};

use nsh_overlay::{
    Surface,
    engine::{Bundle, Clock, ColorScheme, EngineConfig},
    openvr::Ray,
};

const PIXELS: [u32; 2] = [1200, 640];

fn ray(down: bool) -> [Option<Ray>; 2] {
    [
        None,
        Some(Ray {
            point: Some([166.0 / 600.0, 0.8]),
            down,
        }),
    ]
}

fn region(frame: &[u8], y: usize, height: usize) -> &[u8] {
    let row = PIXELS[0] as usize * 4;
    &frame[row * y..row * (y + height)]
}

#[test]
#[ignore = "builds the timer bundle with the NSH CLI"]
fn controller_and_keyboard_operate_the_same_tsx_timer() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let output = root.join("../../target/timer");
    assert!(
        Command::new("nsh")
            .arg("build")
            .arg(root.join("examples/timer"))
            .arg("--out")
            .arg(&output)
            .status()
            .unwrap()
            .success()
    );
    let clock = Clock::manual(SystemTime::UNIX_EPOCH);
    let mut config = EngineConfig::new(Bundle::read(&output.join("bundle.js")).unwrap());
    config.clock = clock.clone();
    config.environment.pixel_ratio = 2.0;
    config.environment.color_scheme = ColorScheme::Dark;
    let mut surface = Surface::new(config, PIXELS).unwrap();
    let start = surface.render().unwrap().unwrap().to_vec();
    let digits = region(&start, 134, 265);
    let button = |frame: &[u8]| -> [u8; 4] { region(frame, 516, 1)[600..604].try_into().unwrap() };
    assert_ne!(button(&start), start[..4]);
    assert!(surface.render().unwrap().is_none());
    assert_eq!(surface.point(ray(false), false), Some((1, false)));
    let hover = button(surface.render().unwrap().unwrap());
    assert_ne!(hover, button(&start));
    surface.point(ray(true), false);
    assert_ne!(button(surface.render().unwrap().unwrap()), hover);
    surface.point([None; 2], false);
    surface.render().unwrap();
    clock.advance_to(clock.now() + Duration::from_secs(2));
    surface.suspend();
    assert!(surface.render().unwrap().unwrap() == start);
    surface.point(ray(false), false);
    surface.point(ray(true), false);
    assert_eq!(surface.point(ray(false), false), Some((1, true)));
    surface.point([None; 2], false);
    let running = surface.render().unwrap().unwrap();
    assert!(region(running, 446, 134) != region(&start, 446, 134));
    assert!(region(running, 134, 265) == digits);
    surface.suspend();
    clock.advance_to(clock.now() + Duration::from_secs(2));
    assert!(region(surface.render().unwrap().unwrap(), 134, 265) != digits);
    surface.focus_next(true);
    surface.activate();
    assert!(region(surface.render().unwrap().unwrap(), 134, 265) == digits);
    clock.advance_to(clock.now() + Duration::from_secs(2));
    surface.resize([600, 320]).unwrap();
    assert_eq!(surface.render().unwrap().unwrap().len(), 600 * 320 * 4);
    surface.resize(PIXELS).unwrap();
    assert!(region(surface.render().unwrap().unwrap(), 134, 265) == digits);
}
