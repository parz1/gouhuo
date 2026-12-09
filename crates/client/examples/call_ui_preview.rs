// SPDX-License-Identifier: GPL-3.0-or-later

//! Deterministic actual Slint software rendering + pointer/keyboard fixture checks.
//! cargo run -p client --example call_ui_preview --offline
use std::{rc::Rc, time::Duration};

use slint::{
    platform::{
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
        Platform, WindowAdapter, WindowEvent,
    },
    ComponentHandle, Model,
};

slint::include_modules!();
#[allow(dead_code)]
#[path = "../src/campfire/mod.rs"]
mod campfire;
#[path = "../src/call/fixture.rs"]
mod fixture;

struct PreviewPlatform {
    window: Rc<MinimalSoftwareWindow>,
}
thread_local! {
    static PREVIEW_TIME: std::cell::Cell<Duration> = const { std::cell::Cell::new(Duration::from_secs(1)) };
}
impl Platform for PreviewPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.window.clone())
    }
    fn duration_since_start(&self) -> Duration {
        PREVIEW_TIME.with(|time| time.get())
    }
}

fn render(window: &MinimalSoftwareWindow, w: u32, h: u32, scale: f32, path: &std::path::Path) {
    window.dispatch_event(WindowEvent::ScaleFactorChanged {
        scale_factor: scale,
    });
    window.set_size(slint::LogicalSize::new(w as f32, h as f32));
    let physical = window.size();
    // First draw resolves layout callbacks and prepares the official scene fixture.
    for iteration in 0..3 {
        PREVIEW_TIME.with(|time| time.set(time.get() + Duration::from_millis(200)));
        slint::platform::update_timers_and_animations();
        let mut pixels =
            slint::SharedPixelBuffer::<slint::Rgb8Pixel>::new(physical.width, physical.height);
        window.request_redraw();
        window.draw_if_needed(|renderer| {
            renderer.render(pixels.make_mut_slice(), physical.width as usize);
        });
        if iteration < 2 {
            continue;
        }
        let mut png = resvg::tiny_skia::Pixmap::new(physical.width, physical.height).unwrap();
        for (src, dst) in pixels
            .as_slice()
            .iter()
            .zip(png.data_mut().as_chunks_mut::<4>().0)
        {
            dst.copy_from_slice(&[src.r, src.g, src.b, 255]);
        }
        png.save_png(path).unwrap();
    }
}

fn click(app: &App, x: f32, y: f32) {
    let position = slint::LogicalPosition::new(x, y);
    let button = slint::platform::PointerEventButton::Left;
    app.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    app.window()
        .dispatch_event(WindowEvent::PointerPressed { position, button });
    app.window()
        .dispatch_event(WindowEvent::PointerReleased { position, button });
}
fn key(app: &App, text: impl Into<slint::SharedString>) {
    let text = text.into();
    app.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    app.window()
        .dispatch_event(WindowEvent::KeyReleased { text });
}

fn warm_focus_pixels(path: &std::path::Path, bounds: (u32, u32, u32, u32)) -> usize {
    let pixmap = resvg::tiny_skia::Pixmap::load_png(path).unwrap();
    let (left, top, right, bottom) = bounds;
    let mut count = 0;
    for y in top..bottom {
        for x in left..right {
            let offset = ((y * pixmap.width() + x) * 4) as usize;
            let rgba = &pixmap.data()[offset..offset + 4];
            if rgba[0] > 215 && (150..190).contains(&rgba[1]) && (65..115).contains(&rgba[2]) {
                count += 1;
            }
        }
    }
    count
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(PreviewPlatform {
        window: window.clone(),
    }))?;
    let app = App::new()?;
    let fixture = fixture::Fixture::install(&app);
    app.show()?;
    let folder = std::path::PathBuf::from(
        std::env::var_os("GOUHUO_PREVIEW_OUTPUT").unwrap_or_else(|| "docs/design/rebuild".into()),
    );
    std::fs::create_dir_all(&folder)?;
    if std::env::args().any(|arg| arg == "--home-only") {
        let stage = std::cell::RefCell::new(campfire::Stage::close_up());
        stage.borrow_mut().set_channel(0);
        let weak = app.as_weak();
        app.global::<HomeState>()
            .on_home_fire_resized(move |width, height| {
                let mut stage = stage.borrow_mut();
                if stage.set_size((width, height)) {
                    weak.unwrap()
                        .global::<HomeState>()
                        .set_home_fire(stage.still());
                }
            });
        app.global::<Session>().set_connected(false);
        app.set_show_settings(false);
        let home = app.global::<HomeState>();
        home.set_has_hero(false);
        home.set_has_servers(false);
        for (width, height) in [(400, 360), (760, 520)] {
            render(
                &window,
                width,
                height,
                1.0,
                &folder.join(format!("home-{width}x{height}.png")),
            );
        }
        return Ok(());
    }
    let settings_keyboard_only = std::env::args().any(|arg| arg == "--settings-keyboard-only");
    if settings_keyboard_only || std::env::args().any(|arg| arg == "--settings-only") {
        let downloads = Rc::new(std::cell::Cell::new(0));
        let count = downloads.clone();
        app.global::<Updates>()
            .on_download_installer(move || count.set(count.get() + 1));
        app.set_show_settings(true);
        app.global::<Updates>()
            .set_current_version(env!("CARGO_PKG_VERSION").into());
        app.global::<Audio>().set_capture_devices(
            Rc::new(slint::VecModel::from(vec!["系统默认麦克风".into()])).into(),
        );
        app.global::<Audio>().set_render_devices(
            Rc::new(slint::VecModel::from(vec!["系统默认扬声器".into()])).into(),
        );
        app.global::<Audio>()
            .set_capture_in_use("系统默认麦克风".into());
        let history = app.global::<History>();
        history.set_available(true);
        history.set_summary("最近状态：等待重连 · 2026-10-06 08:30:02 UTC".into());
        history.set_report("2026-10-06 08:30:02 UTC\n等待重连 · 本机连接 9ab1a4c0 · 第 1 代\n重连第 2 次，等待 2.0 秒\n长时间未收到服务器响应 · 本机观测\n\n2026-10-06 08:20:00 UTC\n服务器已连接 · 本机连接 9ab1a4c0 · 第 1 代".into());
        let clears = Rc::new(std::cell::Cell::new(0));
        let count = clears.clone();
        history.on_clear(move || count.set(count.get() + 1));
        if settings_keyboard_only {
            app.set_settings_tab(0);
            render(
                &window,
                400,
                360,
                1.0,
                &folder.join("keyboard-navigation-before.png"),
            );
            click(&app, 80.0, 122.0);
            key(&app, slint::platform::Key::Tab);
            key(&app, " ");
            assert_eq!(
                app.get_settings_tab(),
                1,
                "Tab from the audio category must reach notifications and Space must activate it"
            );
            key(&app, slint::platform::Key::Tab);
            key(&app, slint::platform::Key::Return);
            assert_eq!(
                app.get_settings_tab(),
                2,
                "Tab and Return must reach general settings"
            );
            key(&app, slint::platform::Key::Tab);
            key(&app, " ");
            assert_eq!(
                app.get_settings_tab(),
                3,
                "Tab and Space must reach updates"
            );
            key(&app, slint::platform::Key::Tab);
            key(&app, " ");
            assert_eq!(
                app.get_settings_tab(),
                4,
                "keyboard must reach history in a minimum-size window"
            );
            app.global::<Session>().set_connected(false);
            render(&window, 400, 360, 1.0, &folder.join("history-offline.png"));
            assert!(app.get_show_settings());
            assert_eq!(app.get_settings_tab(), 4);
            history.set_show_clear(true);
            render(
                &window,
                400,
                360,
                1.0,
                &folder.join("history-clear-confirmation.png"),
            );
            key(&app, slint::platform::Key::Escape);
            assert!(!history.get_show_clear());
            assert_eq!(clears.get(), 0, "Escape must not clear history");
            key(&app, " ");
            assert!(
                history.get_show_clear(),
                "dismissal must restore clear-button focus"
            );
            key(&app, slint::platform::Key::Tab);
            key(&app, slint::platform::Key::Tab);
            key(&app, " ");
            assert!(
                !history.get_show_clear(),
                "Tab must cycle within the confirmation dialog"
            );
            assert_eq!(clears.get(), 0);
            key(&app, " ");
            assert!(history.get_show_clear());
            key(&app, slint::platform::Key::Tab);
            key(&app, slint::platform::Key::Return);
            assert_eq!(
                clears.get(),
                1,
                "only explicit confirmation may request clear"
            );
            assert!(!history.get_show_clear());

            render(
                &window,
                400,
                360,
                1.0,
                &folder.join("keyboard-navigation-after.png"),
            );
            app.global::<Session>().set_connected(true);
            for (width, height, gear_x, gear_y) in
                [(400, 360, 370.0, 331.0), (760, 520, 730.0, 487.0)]
            {
                app.set_show_settings(false);
                app.set_settings_tab(0);
                render(
                    &window,
                    width,
                    height,
                    1.0,
                    &folder.join(format!("settings-trigger-{width}.png")),
                );
                click(&app, gear_x, gear_y);
                assert!(
                    app.get_show_settings(),
                    "the real settings trigger must open settings"
                );
                render(
                    &window,
                    width,
                    height,
                    1.0,
                    &folder.join(format!("settings-entry-focus-{width}.png")),
                );
                key(&app, slint::platform::Key::Tab);
                key(&app, " ");
                assert_eq!(
                    app.get_settings_tab(),
                    1,
                    "opening settings must focus the selected audio category"
                );
                click(&app, 24.0, 38.0);
                assert!(!app.get_show_settings());
                render(
                    &window,
                    width,
                    height,
                    1.0,
                    &folder.join(format!("settings-return-focus-{width}.png")),
                );
                key(&app, " ");
                assert!(
                    app.get_show_settings(),
                    "returning from settings must restore focus to its trigger"
                );
                render(
                    &window,
                    width,
                    height,
                    1.0,
                    &folder.join(format!("settings-reopened-{width}.png")),
                );
                click(&app, 24.0, 38.0);
                render(
                    &window,
                    width,
                    height,
                    1.0,
                    &folder.join(format!("settings-closed-{width}.png")),
                );
            }
            println!("Settings category keyboard traversal passed.");
            return Ok(());
        }
        for scale in [1.0, 1.25, 1.5, 2.0] {
            let folder = folder.join(format!("settings-{}pct", (scale * 100.0) as u32));
            std::fs::create_dir_all(&folder)?;
            for (w, h) in [(400, 360), (760, 520), (1000, 720)] {
                for tab in 0..5 {
                    app.set_settings_tab(tab);
                    render(
                        &window,
                        w,
                        h,
                        scale,
                        &folder.join(format!("settings-{tab}-{w}.png")),
                    );
                }
                app.set_settings_tab(3);
                for status in 0..5 {
                    let updates = app.global::<Updates>();
                    updates.set_status(status);
                    updates.set_checked(status == 2 || status == 3);
                    updates.set_latest_version(if status == 3 { "0.4.0" } else { "" }.into());
                    updates.set_error(
                        if status == 4 {
                            "暂时无法连接发布服务，请检查网络后重试。"
                        } else {
                            ""
                        }
                        .into(),
                    );
                    render(
                        &window,
                        w,
                        h,
                        scale,
                        &folder.join(format!("update-{status}-{w}.png")),
                    );
                }
                let updates = app.global::<Updates>();
                updates.set_status(3);
                updates.set_latest_version("0.4.0".into());
                updates.set_error("".into());
                updates.set_source("官方更新源".into());
                updates.set_notes("改善设置页与更新提醒。\n新增官方更新源，失败时自动切换 GitHub。\n安装后保留原有身份和偏好设置。".into());
                updates.set_has_download(true);
                updates.set_show_dialog(true);
                render(
                    &window,
                    w,
                    h,
                    scale,
                    &folder.join(format!("update-dialog-{w}.png")),
                );
                let dialog_w = (w as f32 - 32.0).min(440.0);
                let dialog_h = (h as f32 - 32.0).min(520.0);
                let button_x =
                    (w as f32 - dialog_w) / 2.0 + 24.0 + (dialog_w - 64.0) / 3.0 * 2.5 + 16.0;
                let button_y = (h as f32 - dialog_h) / 2.0 + dialog_h - 42.0;
                let before = downloads.get();
                click(&app, button_x, button_y);
                assert_eq!(
                    downloads.get(),
                    before + 1,
                    "installer button must dispatch its own action"
                );
                key(&app, slint::platform::Key::Escape);
                assert!(
                    !updates.get_show_dialog(),
                    "Escape must close the update dialog"
                );
                assert_eq!(
                    updates.get_latest_version(),
                    "0.4.0",
                    "dismissal preserves release information"
                );
                updates.set_show_dialog(true);
                render(
                    &window,
                    w,
                    h,
                    scale,
                    &folder.join(format!("update-dialog-keyboard-{w}.png")),
                );
                key(&app, slint::platform::Key::Tab);
                key(&app, " ");
                assert!(
                    !updates.get_show_dialog(),
                    "the close button must work with Tab and Space"
                );
                updates.set_show_dialog(true);
                render(
                    &window,
                    w,
                    h,
                    scale,
                    &folder.join(format!("update-dialog-backdrop-{w}.png")),
                );
                click(&app, 2.0, 2.0);
                assert!(
                    !updates.get_show_dialog(),
                    "the backdrop must dismiss the dialog"
                );
            }
        }
        app.set_settings_tab(0);
        render(
            &window,
            760,
            520,
            1.0,
            &folder.join("settings-navigation.png"),
        );
        click(&app, 80.0, 266.0);
        assert_eq!(
            app.get_settings_tab(),
            3,
            "update tab must respond to pointer input"
        );
        // Regression: switching categories must discard the previous scroll offset.
        for scale in [1.0, 1.25, 1.5, 2.0] {
            app.global::<Audio>().set_ptt_mode(false);
            app.set_settings_tab(3);
            let suffix = (scale * 100.0) as u32;
            render(
                &window,
                400,
                360,
                scale,
                &folder.join(format!("category-before-scroll-{suffix}.png")),
            );
            app.window().dispatch_event(WindowEvent::PointerScrolled {
                position: slint::LogicalPosition::new(300.0, 220.0),
                delta_x: 0.0,
                delta_y: -250.0,
            });
            render(
                &window,
                400,
                360,
                scale,
                &folder.join(format!("category-scrolled-{suffix}.png")),
            );
            click(&app, 80.0, 122.0);
            assert_eq!(app.get_settings_tab(), 0);
            render(
                &window,
                400,
                360,
                scale,
                &folder.join(format!("category-reset-{suffix}.png")),
            );
            click(&app, 310.0, 156.0);
            assert!(app.global::<Audio>().get_ptt_mode(), "switching categories after scrolling must leave the new mode control reachable ({scale}x DPI)");
        }
        println!(
            "Settings sections and update states rendered; navigation and dialog dismissal passed."
        );
        return Ok(());
    }
    if std::env::args().any(|arg| arg == "--weak-network-only") {
        let exports = Rc::new(std::cell::Cell::new(0));
        let count = exports.clone();
        app.global::<Call>()
            .on_export_diagnostics(move || count.set(count.get() + 1));
        let weak = app.as_weak();
        app.global::<Call>().on_set_diagnostic_recording(move |on| {
            let app = weak.upgrade().unwrap();
            let call = app.global::<Call>();
            call.set_diagnostic_recording(on);
            call.set_diagnostic_export_status(
                if on {
                    "时间线正在记录；可直接导出最近的故障经过。"
                } else {
                    "时间线已暂停，已有记录保留，可以导出。"
                }
                .into(),
            );
        });
        for (w, h) in [(400, 360), (760, 520)] {
            for scale in [1.0, 2.0] {
                fixture.apply("weak-network");
                render(
                    &window,
                    w,
                    h,
                    scale,
                    &folder.join(format!("quality-{w}x{h}-{scale}.png")),
                );
                app.global::<Call>().set_diagnostics_open(true);
                render(
                    &window,
                    w,
                    h,
                    scale,
                    &folder.join(format!("timeline-{w}x{h}-{scale}.png")),
                );
                let (pause_x, row_y, export_x) = if w == 400 {
                    (106.0, 165.0, 300.0)
                } else {
                    (353.0, 141.0, 615.0)
                };
                click(&app, pause_x, row_y);
                assert!(
                    !app.global::<Call>().get_diagnostic_recording(),
                    "pause button must freeze the timeline"
                );
                render(
                    &window,
                    w,
                    h,
                    scale,
                    &folder.join(format!("timeline-paused-{w}x{h}-{scale}.png")),
                );
                let before = exports.get();
                click(&app, export_x, row_y);
                assert_eq!(
                    exports.get(),
                    before + 1,
                    "export must remain available while paused"
                );
                click(&app, pause_x, row_y);
                assert!(
                    app.global::<Call>().get_diagnostic_recording(),
                    "continue button must resume"
                );
            }
        }
        println!(
            "Timeline pause/resume/export pointer interactions passed at both sizes and scales."
        );
        return Ok(());
    }
    if std::env::args().any(|arg| arg == "--resilience-only") {
        let retries = Rc::new(std::cell::Cell::new(0));
        let count = retries.clone();
        app.global::<Audio>()
            .on_retry_voice(move || count.set(count.get() + 1));
        for (w, h) in [(400, 360), (760, 520)] {
            for scale in [1.0, 2.0] {
                fixture.apply("apm-failed");
                render(
                    &window,
                    w,
                    h,
                    scale,
                    &folder.join(format!("apm-call-{w}x{h}-{scale}.png")),
                );
                let before = retries.get();
                click(&app, w as f32 - 44.0, if w == 400 { 104.0 } else { 80.0 });
                assert_eq!(
                    retries.get(),
                    before + 1,
                    "APM retry must respond to pointer input at both scales"
                );
                app.set_show_settings(true);
                app.set_settings_tab(0);
                render(
                    &window,
                    w,
                    h,
                    scale,
                    &folder.join(format!("apm-settings-{w}x{h}-{scale}.png")),
                );
                fixture.apply("capture-failed");
                app.global::<Audio>()
                    .set_voice_error("麦克风采集已停滞，正在尝试恢复；请检查设备。".into());
                app.global::<Call>()
                    .set_recovery_message(app.global::<Audio>().get_voice_error());
                render(
                    &window,
                    w,
                    h,
                    scale,
                    &folder.join(format!("capture-stalled-{w}x{h}-{scale}.png")),
                );
                fixture.apply("render-failed");
                app.global::<Audio>()
                    .set_voice_error("播放已停滞，正在尝试恢复；麦克风仍可能在发送。".into());
                app.global::<Call>()
                    .set_recovery_message(app.global::<Audio>().get_voice_error());
                render(
                    &window,
                    w,
                    h,
                    scale,
                    &folder.join(format!("render-stalled-{w}x{h}-{scale}.png")),
                );
            }
        }
        return Ok(());
    }
    if std::env::args().any(|arg| arg == "--fallback-only") {
        for (w, h) in [(400, 360), (760, 520)] {
            for scale in [1.0, 2.0] {
                fixture.apply("tcp-fallback");
                render(
                    &window,
                    w,
                    h,
                    scale,
                    &folder.join(format!("fallback-{w}x{h}-{scale}.png")),
                );
                let call = app.global::<Call>();
                call.set_diagnostics_open(true);
                call.set_diagnostic_recording(true);
                call.set_diagnostic_export_status(r"已导出：C:\Users\Example\AppData\Local\gouhuo\diagnostics\diagnostics-1791060000000.txt".into());
                render(
                    &window,
                    w,
                    h,
                    scale,
                    &folder.join(format!("diagnostics-{w}x{h}-{scale}.png")),
                );
            }
        }
        return Ok(());
    }
    let quick = std::env::args().any(|arg| arg == "--quick");
    if !quick {
        for (w, h) in [
            (400, 360),
            (400, 520),
            (639, 360),
            (640, 360),
            (641, 360),
            (735, 520),
            (736, 520),
            (737, 520),
            (760, 520),
            (1024, 720),
        ] {
            for scale in [1.0, 1.25, 1.5, 2.0] {
                fixture.apply("long-nickname-key");
                render(
                    &window,
                    w,
                    h,
                    scale,
                    &folder.join(format!(
                        "geometry-{w}x{h}-{}pct.png",
                        (scale * 100.0) as u32
                    )),
                );
            }
        }
    }
    let cases = if quick {
        &fixture::CASES[..2]
    } else {
        fixture::CASES
    };
    for case in cases {
        for (w, h) in [(760, 520), (400, 360)] {
            fixture.apply(case);
            assert!(
                !app.global::<Call>().get_self_status().is_empty(),
                "each fixture must supply its view-model status"
            );
            let recovery_expected = matches!(
                *case,
                "reconnecting" | "capture-failed" | "render-failed" | "udp-failed"
            );
            assert_eq!(
                !app.global::<Call>().get_recovery_message().is_empty(),
                recovery_expected,
                "fixture recovery projection for {case}"
            );
            if *case == "render-failed" {
                assert!(
                    app.global::<Audio>().get_transmitting(),
                    "output failure still projects actual sending"
                );
            }
            if matches!(
                *case,
                "capture-failed" | "udp-failed" | "reconnecting" | "deafened" | "muted"
            ) {
                assert!(
                    !app.global::<Audio>().get_transmitting(),
                    "the fixture model must supply its effective sending fact"
                );
            }
            render(
                &window,
                w,
                h,
                1.0,
                &folder.join(format!("{case}-{w}x{h}.png")),
            );
        }
    }
    fixture.apply("vad-waiting");
    render(&window, 400, 360, 1.0, &folder.join("pointer-keyboard.png"));
    click(&app, 70.0, 331.0);
    assert!(
        app.global::<Audio>().get_self_muted(),
        "minimum dock mute button must be reachable"
    );
    key(&app, " ");
    assert!(
        !app.global::<Audio>().get_self_muted(),
        "Space must activate the focused mute button"
    );
    click(&app, 235.0, 331.0);
    assert!(
        app.global::<Audio>().get_self_deafened() && app.global::<Audio>().get_self_muted(),
        "closing sound also mutes"
    );
    click(&app, 70.0, 331.0);
    assert!(
        app.global::<Audio>().get_self_muted(),
        "disabled open mic cannot bypass deafening"
    );
    click(&app, 235.0, 331.0);
    assert!(
        !app.global::<Audio>().get_self_deafened() && app.global::<Audio>().get_self_muted(),
        "opening sound retains mute intent"
    );
    click(&app, 40.0, 56.0);
    assert!(
        app.global::<Call>().get_tree_open(),
        "channel navigation is reachable"
    );
    click(&app, 70.0, 331.0);
    assert!(
        !app.global::<Audio>().get_self_muted(),
        "dock remains reachable under navigation"
    );
    key(&app, slint::platform::Key::Escape);
    assert!(
        !app.global::<Call>().get_tree_open(),
        "Escape closes navigation without leaving"
    );
    key(&app, " ");
    assert!(
        app.global::<Call>().get_tree_open(),
        "closing navigation returns focus to its trigger"
    );
    key(&app, slint::platform::Key::Escape);
    fixture.open_member(4);
    render(&window, 400, 360, 1.0, &folder.join("pointer-member.png"));
    key(&app, slint::platform::Key::Escape);
    assert_eq!(
        app.global::<Call>().get_member_id(),
        -1,
        "Escape closes the host member menu"
    );
    // Use the actual compact member button, rather than the F4 fixture shortcut.
    // Rendering between Escape and Space destroys the old menu before testing
    // that focus returned to the same member's existing delegate.
    for scale in [1.0, 2.0] {
        fixture.apply("reconnecting");
        let path = folder.join(format!(
            "focus-compact-recovery-{}pct.png",
            (scale * 100.0) as u32
        ));
        render(&window, 400, 360, scale, &path);
        let member = app
            .global::<Call>()
            .get_seats()
            .iter()
            .find(|seat| seat.present && !seat.is_me)
            .unwrap();
        click(&app, 200.0, 213.0);
        assert_eq!(
            app.global::<Call>().get_member_id(),
            member.id,
            "the visible compact member button must open its own member"
        );
        render(&window, 400, 360, scale, &path);
        for opening in ["pointer", "keyboard"] {
            key(&app, slint::platform::Key::Escape);
            render(&window, 400, 360, scale, &path);
            assert_eq!(app.global::<Call>().get_member_id(), -1);
            key(&app, " ");
            assert_eq!(
                app.global::<Call>().get_member_id(),
                member.id,
                "Escape after a {opening} opening must return focus to the same compact member ({scale}x DPI)"
            );
            render(&window, 400, 360, scale, &path);
        }
        key(&app, slint::platform::Key::Escape);
        render(&window, 400, 360, scale, &path);
    }
    // A recovery banner leaves only ~95 logical pixels of ordinary content.
    // The host must borrow the header area so these actual controls can be
    // reached without scrolling, while the fixed dock still closes the menu.
    for case in [
        "reconnecting",
        "capture-failed",
        "render-failed",
        "udp-failed",
    ] {
        for scale in [1.0, 2.0] {
            fixture.apply(case);
            render(
                &window,
                400,
                360,
                scale,
                &folder.join("recovery-menu-warmup.png"),
            );
            fixture.open_member(4);
            let path = folder.join(format!(
                "recovery-member-controls-{case}-{}pct.png",
                (scale * 100.0) as u32
            ));
            render(&window, 400, 360, scale, &path);
            assert_eq!(app.global::<Call>().get_member_id(), 4);
            assert_eq!(app.global::<Call>().get_member_data().volume, 100);
            click(&app, 300.0, 120.0);
            let pointer_volume = app.global::<Call>().get_member_data().volume;
            assert!(
                pointer_volume > 150,
                "the fully visible recovery-menu slider must accept a pointer click ({case}, {scale})"
            );
            key(&app, slint::platform::Key::RightArrow);
            assert!(
                app.global::<Call>().get_member_data().volume > pointer_volume,
                "the recovery-menu slider must retain keyboard focus"
            );
            click(&app, 200.0, 170.0);
            assert_eq!(
                app.global::<Call>().get_member_data().volume,
                0,
                "personal mute must be fully reachable without scrolling"
            );
            render(&window, 400, 360, scale, &path);
            let recovery = app.global::<Call>().get_recovery_message();
            click(&app, 70.0, 331.0);
            assert!(
                app.global::<Audio>().get_self_muted(),
                "SelfDock must remain reachable below the expanded host"
            );
            assert_eq!(
                app.global::<Call>().get_member_id(),
                -1,
                "using SelfDock must close the expanded member menu"
            );
            assert_eq!(
                app.global::<Call>().get_recovery_message(),
                recovery,
                "closing the menu must preserve recovery presentation"
            );
        }
    }
    // Check the actual focus border and keyboard reactivation after both close paths.
    // A plain clickable callback would not prove that the original dock entry has focus.
    for width in [400, 760] {
        fixture.apply("vad-waiting");
        render(
            &window,
            width,
            520,
            1.0,
            &folder.join("focus-layout-warmup.png"),
        );
        // Use the documented minimum height for the two-line dock fixture.
        let height = if width == 400 { 360 } else { 520 };
        render(
            &window,
            width,
            height,
            1.0,
            &folder.join("focus-layout-warmup.png"),
        );
        let (mode_x, dock_y, close_x, mode_close_y, identity_close_y, mode_bounds, identity_bounds) =
            if width == 400 {
                (
                    310.0,
                    276.0,
                    334.0,
                    113.0,
                    113.0,
                    (246, 262, 390, 290),
                    (48, 270, 110, 276),
                )
            } else {
                (
                    370.0,
                    480.0,
                    619.0,
                    160.0,
                    175.0,
                    (280, 466, 474, 494),
                    (48, 472, 120, 478),
                )
            };
        click(&app, mode_x, dock_y);
        key(&app, slint::platform::Key::Escape);
        let path = folder.join(format!("focus-mode-escape-{width}.png"));
        render(&window, width, height, 1.0, &path);
        assert!(
            warm_focus_pixels(&path, mode_bounds) > 40,
            "Escape must restore the talk-mode focus border"
        );
        key(&app, " ");
        click(&app, close_x, mode_close_y);
        let path = folder.join(format!("focus-mode-close-{width}.png"));
        render(&window, width, height, 1.0, &path);
        assert!(
            warm_focus_pixels(&path, mode_bounds) > 40,
            "the close button must restore the talk-mode entry"
        );
        key(&app, " ");
        key(&app, slint::platform::Key::Tab);
        key(&app, slint::platform::Key::Tab);
        key(&app, " ");
        assert!(
            app.global::<Audio>().get_ptt_mode(),
            "restored mode focus must reopen the menu and select PTT with the keyboard"
        );
        click(&app, 60.0, dock_y);
        key(&app, slint::platform::Key::Escape);
        let path = folder.join(format!("focus-identity-escape-{width}.png"));
        render(&window, width, height, 1.0, &path);
        assert!(
            warm_focus_pixels(&path, identity_bounds) > 40,
            "Escape must restore the identity focus border"
        );
        key(&app, " ");
        click(&app, close_x, identity_close_y);
        let path = folder.join(format!("focus-identity-close-{width}.png"));
        render(&window, width, height, 1.0, &path);
        assert!(
            warm_focus_pixels(&path, identity_bounds) > 40,
            "the close button must restore the identity entry"
        );
    }
    fixture.write_timings(&folder.join(if quick {
        "offline-scene-timings-quick.csv"
    } else {
        "offline-scene-timings.csv"
    }))?;
    println!(
        "{} Slint software snapshots at logical breakpoints/DPI, and pointer/keyboard checks passed. No audio/network/settings used.",
        if quick { 4 } else { 80 }
    );
    Ok(())
}
