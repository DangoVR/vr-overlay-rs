use std::{env, path::Path};

use nsh_overlay::{
    Surface,
    engine::{Bundle, ColorScheme, EngineConfig},
};

const PIXELS: [u32; 2] = [1200, 640];

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if !matches!(&args[..], [_, show] if show == "--show")
        && !matches!(&args[..], [_, mode, _] if mode == "--preview" || mode == "--light")
    {
        return Err("usage: panel BUNDLE.js (--preview OUT.png | --light OUT.png | --show)".into());
    }
    let mut config = EngineConfig::new(Bundle::read(Path::new(&args[0]))?);
    config.environment.pixel_ratio = 2.0;
    config.environment.color_scheme = if args[1] == "--light" {
        ColorScheme::Light
    } else {
        ColorScheme::Dark
    };
    let mut surface = Surface::new(config, PIXELS)?;
    if let Some(path) = args.get(2) {
        let frame = surface.render()?.ok_or("missing initial frame")?;
        tiny_skia::PixmapRef::from_bytes(frame, PIXELS[0], PIXELS[1])
            .ok_or("invalid frame")?
            .save_png(path)?;
        return Ok(());
    }
    #[cfg(any(windows, target_os = "linux"))]
    {
        use nsh_overlay::openvr::{Config, Geometry, InputConfig, Overlay};
        let mut overlay = Overlay::connect(
            Config {
                key: c"org.example.breaktimer.panel",
                name: c"Break timer",
                pixels: PIXELS,
                dashboard: None,
                input: Some(
                    InputConfig::new(
                        &Path::new(env!("CARGO_MANIFEST_DIR"))
                            .join("examples/timer/input/actions.json"),
                        c"/actions/timer",
                        c"/actions/timer/in/aim",
                        c"/actions/timer/in/click",
                    )
                    .with_haptic(c"/actions/timer/out/haptic"),
                ),
            },
            Geometry {
                width: 1.2,
                height: 0.64,
                y: -0.1,
                z: -1.5,
            },
            false,
        )?;
        if !overlay.has_input() {
            return Err("SteamVR did not load the timer's controller actions".into());
        }
        while !overlay.quit_requested() {
            overlay.poll_input();
            surface.present(&mut overlay, false)?;
            let poll = if overlay.dashboard_visible() { 100 } else { 16 };
            std::thread::park_timeout(std::time::Duration::from_millis(poll));
        }
        Ok(())
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    Err("SteamVR presentation requires Windows or Linux".into())
}
