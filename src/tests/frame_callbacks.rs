use std::sync::atomic::Ordering;
use std::sync::Arc;

use client::{ClientId, SyncData};
use niri_config::Config;
use niri_ipc::SizeChange;
use wayland_client::protocol::wl_surface::WlSurface;

use super::*;

type Size = (u16, u16);

// Without a renderer, all windows count as out of view.
fn set_up() -> (Fixture, ClientId, WlSurface) {
    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));

    let id = f.add_client();
    let window = f.client(id).create_window();
    let surface = window.surface.clone();
    window.commit();
    f.roundtrip(id);

    // Draw twice, because the window becomes active after the first time.
    for _ in 0..2 {
        let (serial, size) = last_configure(&mut f, id, &surface);
        draw(&mut f, id, &surface, Some(serial), size);
    }
    (f, id, surface)
}

fn last_configure(f: &mut Fixture, id: ClientId, surface: &WlSurface) -> (u32, Size) {
    let window = f.client(id).window(surface);
    let (serial, configure) = window.configures_received.last().unwrap();
    let (w, h) = configure.size;
    (*serial, (w as u16, h as u16))
}

fn draw(
    f: &mut Fixture,
    id: ClientId,
    surface: &WlSurface,
    serial: Option<u32>,
    (w, h): Size,
) -> Arc<SyncData> {
    let window = f.client(id).window(surface);
    let frame = window.request_frame();
    window.attach_new_buffer();
    window.set_size(w, h);
    if let Some(serial) = serial {
        window.xdg_surface.ack_configure(serial);
    }
    window.commit();
    f.double_roundtrip(id);
    frame
}

fn is_done(frame: &SyncData) -> bool {
    frame.done.load(Ordering::Relaxed)
}

fn set_width(f: &mut Fixture, width: i32) {
    let change = SizeChange::SetFixed(width);
    f.niri().layout.set_window_width(None, change);
}

fn toggle_fullscreen(f: &mut Fixture) {
    let window = f.niri().layout.focus().unwrap().window.clone();
    f.niri().layout.toggle_fullscreen(&window);
}

#[test]
fn windows_out_of_view_draw_the_size_that_they_were_asked_for() {
    // Each way to resize with the one back.
    let ways: [[fn(&mut Fixture); 2]; 4] = [
        [|f| set_width(f, 500), |f| set_width(f, 936)],
        [
            |f| {
                let change = SizeChange::SetFixed(400);
                f.niri().layout.set_window_height(None, change);
            },
            |f| f.niri().layout.reset_window_height(None),
        ],
        [
            |f| {
                let config = Config::parse_mem("layout { gaps 0; }").unwrap();
                f.niri().layout.update_config(&config);
            },
            |f| f.niri().layout.update_config(&Config::default()),
        ],
        [toggle_fullscreen, toggle_fullscreen],
    ];

    for (way, [resize, resize_back]) in ways.into_iter().enumerate() {
        for case in ["draws late", "responds first", "goes back"] {
            let context = format!("{way}, {case}");
            let (mut f, id, surface) = set_up();
            let (_, old_size) = last_configure(&mut f, id, &surface);

            // Usually, windows have to wait until they are in view.
            let frame = draw(&mut f, id, &surface, None, old_size);
            assert!(!is_done(&frame), "{context}");

            resize(&mut f);
            f.double_roundtrip(id);
            let (first, first_size) = last_configure(&mut f, id, &surface);
            assert_ne!(first_size, old_size, "{context}");
            assert!(is_done(&frame), "{context}");

            let can_draw = |f: &mut Fixture, serial, size| {
                let frame = draw(f, id, &surface, serial, size);
                is_done(&frame)
            };
            let (serial, size) = match case {
                "draws late" => {
                    for _ in 0..5 {
                        assert!(can_draw(&mut f, None, old_size), "{context}");
                    }
                    (Some(first), first_size)
                }
                "responds first" => {
                    assert!(can_draw(&mut f, Some(first), old_size), "{context}");
                    (None, first_size)
                }
                _ => {
                    // While it's drawing the first size, it's asked for the old one again.
                    resize_back(&mut f);
                    f.double_roundtrip(id);
                    assert!(can_draw(&mut f, Some(first), first_size), "{context}");
                    for _ in 0..5 {
                        assert!(can_draw(&mut f, None, first_size), "{context}");
                    }
                    let (second, second_size) = last_configure(&mut f, id, &surface);
                    assert_eq!(second_size, old_size, "{context}");
                    (Some(second), second_size)
                }
            };

            // Once it has the size, it gets no more of them, even if it goes on drawing.
            for serial in [serial, None, None] {
                assert!(!can_draw(&mut f, serial, size), "{context}");
            }
        }
    }
}

#[test]
fn windows_out_of_view_that_keep_their_size_stop_drawing() {
    for responds in [false, true] {
        let (mut f, id, surface) = set_up();
        let (_, old_size) = last_configure(&mut f, id, &surface);

        set_width(&mut f, 500);
        f.double_roundtrip(id);
        let (serial, _) = last_configure(&mut f, id, &surface);
        let serial = responds.then_some(serial);

        let output = f.niri_output(1);
        let others_draw = |f: &mut Fixture| {
            for _ in 0..300 {
                f.niri().queue_redraw(&output);
                f.double_roundtrip(id);
            }
        };

        // It doesn't matter how much other windows draw until it responds.
        others_draw(&mut f);
        let mut frame = draw(&mut f, id, &surface, serial, old_size);
        let mut count = 0;
        while count < 1000 && is_done(&frame) {
            count += 1;
            frame = draw(&mut f, id, &surface, None, old_size);
        }
        let expected = if responds { 1..=5 } else { 100..=500 };
        assert!(expected.contains(&count), "{responds}: {count}");
        others_draw(&mut f);
        assert!(!is_done(&frame), "{responds}");
    }
}
