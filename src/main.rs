#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod core;
mod native;
mod ui;

use gpui::{AppContext, Bounds, WindowBounds, WindowOptions, px, size};
use gpui_component::{Root, Theme, ThemeMode, TitleBar};
use ui::shell::LxPureApp;
use ui::theme::{LxPalette, sync_gpui_theme};

fn main() {
    if std::env::args_os().nth(1).is_some_and(|arg| arg == "--smoke-local-onnx") {
        if let Err(err) = core::karaoke_prep::smoke_local_onnx() {
            eprintln!("{err:#}");
            std::process::exit(1);
        }
        return;
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "sona=info".into()),
        )
        .init();

    let Some(_single_instance) = native::win_host::acquire_single_instance() else {
        return;
    };

    let app = gpui_platform::application().with_assets(gpui_kit_assets::AllAssets);
    app.run(|cx| {
        gpui_component::init(cx);
        Theme::change(ThemeMode::Dark, None, cx);
        sync_gpui_theme(LxPalette::dark(), cx);

        let bounds = Bounds::centered(None, size(px(1180.), px(760.)), cx);
        let mut titlebar = TitleBar::title_bar_options();
        titlebar.title = Some("Sona".into());
        let options = WindowOptions {
            titlebar: Some(titlebar),
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(880.), px(600.))),
            ..TitleBar::window_options()
        };

        cx.open_window(options, |window, cx| {
            let app_view = cx.new(|cx| LxPureApp::new(window, cx));
            cx.new(|cx| Root::new(app_view, window, cx))
        })
        .detach();

        cx.activate(true);
    });
}

#[cfg(test)]
mod tests {
    use crate::native::audio::{NativeAudioApi, NativeAudioPlayer};
    use crate::native::karaoke::NativeKaraokeApi;
    use crate::native::media::NativeMediaApi;
    use std::f32::consts::TAU;

    #[test]
    fn loads_lxaudio_dll_and_verifies_abi_and_codecs() {
        let api = NativeAudioApi::global().expect("lxaudio.dll should load");
        let caps = api.capabilities();
        assert_eq!(caps.abi_version, 1);
        assert!(caps.supports_vorbis, "Vorbis support expected in lxaudio.dll");
        assert!(caps.supports_opus, "Opus support expected in lxaudio.dll");

        let mut player = NativeAudioPlayer::new(true).expect("silent audio player should init");
        player.set_volume(0.75);
        assert_eq!(player.position_ms(), 0);
        assert!(!player.ended());
    }

    #[test]
    fn loads_lxkaraoke_exports_and_pitch_shifts_pcm_frame_exact() {
        let api = NativeKaraokeApi::global().expect("lxkaraoke exports should load");
        let _outputs = api.list_devices(false);
        let _inputs = api.list_devices(true);

        let tmp = std::env::temp_dir().join("sona_pitch_test");
        let _ = std::fs::create_dir_all(&tmp);
        let in_pcm = tmp.join("in.pcm");
        let out_pcm = tmp.join("out.pcm");

        let frames = 22_050usize;
        let mut bytes = Vec::with_capacity(frames * 8);
        for i in 0..frames {
            let t = i as f32 / 44_100.0;
            let l = 0.35 * (TAU * 440.0 * t).sin();
            let r = 0.35 * (TAU * 554.37 * t).sin();
            bytes.extend_from_slice(&l.to_le_bytes());
            bytes.extend_from_slice(&r.to_le_bytes());
        }
        std::fs::write(&in_pcm, &bytes).unwrap();
        api.pitch_shift_pcm(&in_pcm, &out_pcm, 2.0)
            .expect("native pitch shift should succeed");

        let out_bytes = std::fs::read(&out_pcm).unwrap();
        assert_eq!(out_bytes.len(), bytes.len());
        let samples: Vec<f32> = out_bytes
            .chunks_exact(4)
            .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect();
        assert!(samples.iter().all(|s| s.is_finite()));
        assert!(samples.iter().any(|s| s.abs() > 0.1));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn loads_lxmedia_dll_and_trims_working_set() {
        let api = NativeMediaApi::global().expect("lxmedia.dll should load");
        let _ = api.trim_working_set();
    }
}
