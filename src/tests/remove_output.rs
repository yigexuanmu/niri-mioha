use std::time::Duration;

use client::ClientId;
use niri_config::Config;
use smithay::backend::input::{InputTime, KeyState};
use smithay::input::touch::{DownEvent, GrabStartData, MotionEvent, UpEvent};
use smithay::output::Output;
use smithay::reexports::wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::Layer;
use smithay::utils::{Logical, Point, SERIAL_COUNTER};
use wayland_client::protocol::wl_pointer::ButtonState;
use wayland_client::protocol::wl_surface::WlSurface;

use super::grid_input::press_key;
use super::*;
use crate::input::move_grab::MoveGrab;
use crate::input::resize_grab::ResizeGrab;
use crate::input::touch_overview_grab::TouchOverviewGrab;
use crate::input::AnyStartData;
use crate::niri::RedrawState;
use crate::protocols::ext_workspace::ExtWorkspaceHandler;
use crate::tests::client::LayerConfigureProps;

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;

// Two outputs side by side, with the second one focused.
fn set_up(config: Config) -> (Fixture, ClientId) {
    let mut f = Fixture::with_config(config);
    f.add_output(1, (1920, 1080));
    f.add_output(2, (1280, 720));
    f.niri_focus_output(2);
    let id = f.add_client();
    (f, id)
}

fn add_window(f: &mut Fixture, id: ClientId) -> WlSurface {
    let window = f.client(id).create_window();
    let surface = window.surface.clone();
    window.commit();
    f.roundtrip(id);

    let window = f.client(id).window(&surface);
    window.attach_new_buffer();
    window.set_size(100, 100);
    window.ack_last_and_commit();
    f.double_roundtrip(id);
    f.niri_complete_animations();

    surface
}

// What a window that keeps drawing does all the time.
fn draw(f: &mut Fixture, id: ClientId, surface: &WlSurface) {
    let window = f.client(id).window(surface);
    window.attach_new_buffer();
    window.commit();
    f.double_roundtrip(id);
}

fn remove_output(f: &mut Fixture, n: u8) {
    let output = f.niri_output(n);
    f.niri().remove_output(&output);
}

fn button(f: &mut Fixture, id: ClientId, button: u32, state: ButtonState) {
    let pointer = f.client(id).state.virtual_pointer();
    pointer.button(0, button, state);
    pointer.frame();
    f.double_roundtrip(id);
}

fn move_to(f: &mut Fixture, id: ClientId, n: u8, pos: (f64, f64)) {
    let output = f.niri_output(n);
    let geo = f.niri().global_space.output_geometry(&output).unwrap();
    f.niri_state()
        .move_cursor(geo.loc.to_f64() + Point::from(pos));
    f.double_roundtrip(id);
}

fn active_window_center(f: &mut Fixture) -> Point<f64, Logical> {
    let niri = f.niri();
    let output = niri.layout.active_output().unwrap();
    let geo = niri.global_space.output_geometry(output).unwrap();
    let ws = niri.layout.active_workspace().unwrap();
    let active = ws.active_window().unwrap().id();
    let (tile, pos, _) = ws
        .tiles_with_render_positions()
        .find(|(tile, _, _)| tile.window().id() == active)
        .unwrap();
    let center = tile.window_loc() + tile.window_size().downscale(2.).to_point();
    geo.loc.to_f64() + pos + center
}

// Presses the button with Mod held on the active window, at an offset from its center, and moves
// the pointer. Returns where the button was pressed.
fn grab_active_window(
    f: &mut Fixture,
    id: ClientId,
    btn: u32,
    offset: (f64, f64),
    delta: (f64, f64),
) -> Point<f64, Logical> {
    let start = active_window_center(f) + Point::from(offset);
    f.niri_state().move_cursor(start);
    press_key(f, "LWIN", KeyState::Pressed);
    button(f, id, btn, ButtonState::Pressed);
    f.niri_state().move_cursor(start + Point::from(delta));
    f.double_roundtrip(id);
    start
}

fn drag_active_window(f: &mut Fixture, id: ClientId) {
    // Far enough for a tiled window to come out of its column.
    grab_active_window(f, id, BTN_LEFT, (0., 0.), (10., 300.));
    assert!(f.niri().layout.interactive_move_is_moving());
}

// The outputs that the layout gives for the windows, the dragged one first.
fn layout_outputs(f: &mut Fixture) -> Vec<Option<String>> {
    let mut names = Vec::new();
    f.niri().layout.with_windows(|_, output, _, _| {
        names.push(output.map(Output::name));
    });
    names
}

// The outputs that the client knows its surface to be on.
fn client_outputs(f: &mut Fixture, id: ClientId, surface: &WlSurface) -> Vec<String> {
    let state = &f.client(id).state;
    let outputs = &state.surfaces[surface].outputs;
    outputs.iter().map(|o| state.outputs[o].clone()).collect()
}

// Whether the active workspace shows the active window and no other one.
fn active_workspace_has_only_the_active_window(f: &mut Fixture) -> bool {
    let layout = &f.niri().layout;
    let ws = layout.active_workspace().unwrap();
    ws.windows().count() == 1
        && ws.active_window().map(|win| win.id()) == layout.focus().map(|win| win.id())
}

#[test]
fn set_fullscreen_on_removed_output_does_not_panic() {
    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    f.add_output(2, (1280, 720));

    let id = f.add_client();

    let window = f.client(id).create_window();
    let surface = window.surface.clone();
    window.commit();
    f.roundtrip(id);

    let window = f.client(id).window(&surface);
    window.attach_new_buffer();
    window.set_size(100, 100);
    window.ack_last_and_commit();
    f.double_roundtrip(id);

    // Grab the second output's wl_output proxy on the client side.
    let wl_output = f.client(id).output("headless-2");

    // Remove the output on the niri side. Its wl_output global is disabled but not yet
    // destroyed, so the client's wl_output resource is still valid and usable.
    let output = f.niri_output(2);
    f.niri().remove_output(&output);

    // Request fullscreen on the now-removed wl_output. niri must not panic.
    let window = f.client(id).window(&surface);
    window.set_fullscreen(Some(&wl_output));
    f.double_roundtrip(id);
}

#[test]
fn resizing_ends_when_an_output_is_gone() {
    // The first output is the other one, but without it the second one takes its position.
    for (floating, removed) in [(false, 2), (false, 1), (true, 2), (true, 1)] {
        let (mut f, id) = set_up(Config::default());
        let surface = add_window(&mut f, id);
        if floating {
            f.niri().layout.toggle_window_floating(None);
            f.double_roundtrip(id);
            f.niri_complete_animations();
        }

        let mut acked = 0;
        // Takes on the size that niri asks for, and returns the width.
        let mut resize = |f: &mut Fixture| loop {
            let window = f.client(id).window(&surface);
            let (serial, configure) = window.configures_received.last().unwrap();
            let (width, height) = configure.size;
            if *serial == acked {
                return width;
            }
            acked = *serial;
            window.set_size(width as u16, height as u16);
            window.ack_last_and_commit();
            f.double_roundtrip(id);
        };

        // Grab the right edge.
        grab_active_window(&mut f, id, BTN_RIGHT, (40., 0.), (20., 0.));
        let pointer = f.niri().seat.get_pointer().unwrap();
        let is_resizing = || pointer.with_grab(|_, grab| grab.as_any().is::<ResizeGrab>());
        assert_eq!(is_resizing(), Some(true));
        let width = resize(&mut f);

        // The pointer isn't on an output any more, so its next motion takes it to one.
        remove_output(&mut f, removed);
        f.double_roundtrip(id);
        assert!(f.niri().output_under(pointer.current_location()).is_none());
        let virtual_pointer = f.client(id).state.virtual_pointer();
        virtual_pointer.motion(0, 30., 0.);
        virtual_pointer.frame();
        f.double_roundtrip(id);
        assert!(f.niri().output_under(pointer.current_location()).is_some());

        assert_eq!(
            resize(&mut f),
            width,
            "floating: {floating}, removed: {removed}"
        );
        assert!(!pointer.is_grabbed());
        button(&mut f, id, BTN_RIGHT, ButtonState::Released);
    }
}

#[test]
fn resized_window_is_in_view_after_another_output_is_gone() {
    let (mut f, id) = set_up(Config::default());
    // This one fills most of the output.
    let surface = add_window(&mut f, id);
    f.client(id).window(&surface).set_size(1000, 600);
    draw(&mut f, id, &surface);
    let surface = add_window(&mut f, id);

    let right_edge = |f: &mut Fixture| {
        let center = active_window_center(f);
        let output = f.niri().layout.active_output().unwrap().clone();
        let geo = f.niri().global_space.output_geometry(&output).unwrap();
        let ws = f.niri().layout.active_workspace().unwrap();
        let width = ws.active_window().unwrap().window.geometry().size.w;
        center.x - f64::from(geo.loc.x) + f64::from(width) / 2.
    };

    grab_active_window(&mut f, id, BTN_RIGHT, (40., 0.), (100., 0.));
    let window = f.client(id).window(&surface);
    window.set_size(300, 600);
    window.ack_last_and_commit();
    f.double_roundtrip(id);
    f.niri_complete_animations();
    // The view stays where it is during the resize.
    assert!(right_edge(&mut f) > 1280.);

    // Like after a release, the window doesn't have to draw for this.
    remove_output(&mut f, 1);
    f.niri_complete_animations();
    assert!(right_edge(&mut f) <= 1280.);
}

#[test]
fn moving_the_view_ends_when_the_output_is_gone() {
    for delta in [(200., 10.), (10., 200.)] {
        let (mut f, id) = set_up(Config::default());
        let surface = add_window(&mut f, id);
        grab_active_window(&mut f, id, BTN_MIDDLE, (0., 0.), delta);
        assert!(f.niri().seat.get_pointer().unwrap().is_grabbed());

        remove_output(&mut f, 2);
        draw(&mut f, id, &surface);
        move_to(&mut f, id, 1, (300., 500.));
        draw(&mut f, id, &surface);
        button(&mut f, id, BTN_MIDDLE, ButtonState::Released);
        assert!(!f.niri().seat.get_pointer().unwrap().is_grabbed());
    }
}

#[test]
fn drag_and_drop_survives_a_removed_output() {
    let (mut f, id) = set_up(Config::default());
    let surface = add_window(&mut f, id);
    let output = f.niri_output(2);
    let pos = Point::from((1279., 300.));
    f.niri().layout.dnd_update(output, pos);

    remove_output(&mut f, 2);
    f.niri_complete_animations();
    draw(&mut f, id, &surface);

    remove_output(&mut f, 1);
    f.niri_complete_animations();
    draw(&mut f, id, &surface);

    f.add_output(1, (1920, 1080));
    let output = f.niri_output(1);
    f.niri().layout.dnd_update(output, pos);
    f.niri_complete_animations();
    draw(&mut f, id, &surface);
    f.niri().layout.dnd_end();
    draw(&mut f, id, &surface);
}

#[test]
fn pressed_layer_surface_can_draw_after_its_output_is_gone() {
    let (mut f, id) = set_up(Config::default());
    f.roundtrip(id);
    let wl_output = f.client(id).output("headless-2");
    let layer = f.client(id).create_layer(Some(&wl_output), Layer::Top, "");
    let surface = layer.surface.clone();
    layer.set_configure_props(LayerConfigureProps {
        size: Some((200, 200)),
        ..Default::default()
    });
    layer.commit();
    f.roundtrip(id);
    let layer = f.client(id).layer(&surface);
    layer.attach_new_buffer();
    layer.set_size(200, 200);
    layer.ack_last_and_commit();
    f.double_roundtrip(id);

    move_to(&mut f, id, 2, (640., 360.));
    let pointer = f.niri().seat.get_pointer().unwrap();
    assert!(pointer.current_focus().is_some());
    button(&mut f, id, BTN_LEFT, ButtonState::Pressed);
    assert!(pointer.is_grabbed());

    remove_output(&mut f, 2);
    let layer = f.client(id).layer(&surface);
    layer.attach_new_buffer();
    layer.commit();
    f.double_roundtrip(id);
    move_to(&mut f, id, 1, (300., 500.));
    button(&mut f, id, BTN_LEFT, ButtonState::Released);
    assert!(!pointer.is_grabbed());
}

#[test]
fn dragged_window_goes_to_the_remaining_output() {
    let (mut f, id) = set_up(Config::default());
    let surface = add_window(&mut f, id);
    drag_active_window(&mut f, id);
    assert_eq!(client_outputs(&mut f, id, &surface), ["headless-2"]);

    remove_output(&mut f, 2);
    assert_eq!(layout_outputs(&mut f), [Some(String::from("headless-1"))]);
    draw(&mut f, id, &surface);
    assert_eq!(client_outputs(&mut f, id, &surface), ["headless-1"]);

    // The window is still in hand.
    move_to(&mut f, id, 1, (300., 500.));
    assert!(f.niri().layout.interactive_move_is_moving());
    button(&mut f, id, BTN_LEFT, ButtonState::Released);
    assert!(!f.niri().layout.interactive_move_is_moving());
    assert!(active_workspace_has_only_the_active_window(&mut f));
    assert_eq!(client_outputs(&mut f, id, &surface), ["headless-1"]);
}

#[test]
fn dragged_window_lands_in_view_without_another_motion() {
    let (mut f, id) = set_up(Config::default());

    // On the remaining output, look at the empty workspace below a window.
    f.niri_focus_output(1);
    add_window(&mut f, id);
    f.niri().layout.switch_workspace_down(false);
    f.niri_complete_animations();

    f.niri_focus_output(2);
    add_window(&mut f, id);
    drag_active_window(&mut f, id);

    remove_output(&mut f, 2);
    button(&mut f, id, BTN_LEFT, ButtonState::Released);

    let output = f.niri_output(1);
    let layout = &f.niri().layout;
    let monitor = layout.monitor_for_output(&output).unwrap();
    assert_eq!(monitor.active_workspace_idx(), 1);
    assert!(active_workspace_has_only_the_active_window(&mut f));
}

#[test]
fn dragged_window_lands_when_the_last_output_is_gone() {
    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    let id = f.add_client();
    let surface = add_window(&mut f, id);
    drag_active_window(&mut f, id);

    remove_output(&mut f, 1);
    assert!(!f.niri().layout.interactive_move_is_moving());
    assert_eq!(layout_outputs(&mut f), [None]);
    draw(&mut f, id, &surface);
    assert_eq!(client_outputs(&mut f, id, &surface), [""; 0]);

    // The window comes back with its workspace, and stays there while the button is still down.
    f.add_output(1, (1920, 1080));
    draw(&mut f, id, &surface);
    move_to(&mut f, id, 1, (300., 500.));
    button(&mut f, id, BTN_LEFT, ButtonState::Released);
    draw(&mut f, id, &surface);
    assert!(active_workspace_has_only_the_active_window(&mut f));
    assert_eq!(client_outputs(&mut f, id, &surface), ["headless-1"]);
}

#[test]
fn floating_window_keeps_its_place_when_the_last_output_is_gone() {
    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));
    let id = f.add_client();
    add_window(&mut f, id);
    f.niri().layout.toggle_window_floating(None);
    f.niri_complete_animations();
    let before = active_window_center(&mut f);
    drag_active_window(&mut f, id);
    f.niri_complete_animations();

    remove_output(&mut f, 1);
    f.add_output(1, (1920, 1080));
    f.niri_complete_animations();
    let moved = active_window_center(&mut f) - before;
    assert_eq!((moved.x.round(), moved.y.round()), (10., 300.));
}

#[test]
fn dragged_window_follows_to_an_output_that_comes_back() {
    let (mut f, id) = set_up(Config::default());
    let surface = add_window(&mut f, id);
    drag_active_window(&mut f, id);

    remove_output(&mut f, 2);
    draw(&mut f, id, &surface);
    f.add_output(2, (1280, 720));
    draw(&mut f, id, &surface);

    move_to(&mut f, id, 2, (300., 500.));
    assert_eq!(layout_outputs(&mut f), [Some(String::from("headless-2"))]);
    draw(&mut f, id, &surface);
    button(&mut f, id, BTN_LEFT, ButtonState::Released);

    let output = f.niri_output(2);
    assert_eq!(f.niri().layout.active_output(), Some(&output));
    assert!(active_workspace_has_only_the_active_window(&mut f));
    assert_eq!(client_outputs(&mut f, id, &surface), ["headless-2"]);
}

#[test]
fn removing_another_output_leaves_the_drag_alone() {
    let (mut f, id) = set_up(Config::default());
    f.niri_focus_output(1);
    let surface = add_window(&mut f, id);
    drag_active_window(&mut f, id);

    remove_output(&mut f, 2);
    draw(&mut f, id, &surface);
    assert!(f.niri().layout.interactive_move_is_moving());
    assert_eq!(layout_outputs(&mut f), [Some(String::from("headless-1"))]);

    // The last output is a different one than the one that the drag started with.
    f.add_output(2, (1280, 720));
    remove_output(&mut f, 1);
    draw(&mut f, id, &surface);
    assert!(f.niri().layout.interactive_move_is_moving());
    assert_eq!(layout_outputs(&mut f), [Some(String::from("headless-2"))]);
}

#[test]
fn touch_drag_survives_a_removed_output() {
    let (mut f, id) = set_up(Config::default());
    let surface = add_window(&mut f, id);
    let location = active_window_center(&mut f);
    let window = f.niri().layout.focus().unwrap().window.clone();

    let touch = f.niri().seat.add_touch();
    let slot = Some(1).into();
    let serial = SERIAL_COUNTER.next_serial();
    let time = InputTime::from_micros(1);
    let motion = |location| MotionEvent {
        slot,
        location,
        time,
    };
    let state = f.niri_state();
    let start_data = AnyStartData::Touch(GrabStartData {
        focus: None,
        slot,
        location,
    });
    let grab = MoveGrab::new(state, start_data, window, false, None).unwrap();
    touch.down(
        state,
        None,
        &DownEvent {
            slot,
            location,
            serial,
            time,
        },
    );
    touch.set_grab(state, grab, serial);
    touch.motion(state, None, &motion(location + Point::from((10., 300.))));
    touch.frame(state);
    assert!(f.niri().layout.interactive_move_is_moving());
    f.double_roundtrip(id);

    let remaining = f.niri_output(1);
    let is_redraw_queued = |f: &mut Fixture| {
        let state = &f.niri().output_state[&remaining];
        matches!(state.redraw_state, RedrawState::Queued)
    };
    assert!(!is_redraw_queued(&mut f));
    remove_output(&mut f, 2);
    // No pointer motion is there to redraw the output that shows the window now.
    assert!(is_redraw_queued(&mut f));
    draw(&mut f, id, &surface);

    let state = f.niri_state();
    touch.motion(state, None, &motion(Point::from((300., 500.))));
    touch.frame(state);
    assert!(state.niri.layout.interactive_move_is_moving());
    touch.up(state, &UpEvent { slot, serial, time });
    touch.frame(state);
    assert!(!state.niri.layout.interactive_move_is_moving());
    draw(&mut f, id, &surface);
    assert!(active_workspace_has_only_the_active_window(&mut f));
}

fn magnify_second_output(f: &mut Fixture, id: ClientId) {
    f.niri().toggle_magnifier();
    f.niri_complete_animations();
    move_to(f, id, 2, (640., 360.));
    button(f, id, BTN_MIDDLE, ButtonState::Pressed);
    move_to(f, id, 2, (600., 340.));
    let center = f.niri().magnifier_center.borrow().clone().unwrap();
    assert_eq!(center.0, f.niri_output(2));
}

#[test]
fn dragging_the_magnifier_survives_a_removed_output() {
    let mut config = Config::default();
    config.magnifier.track_cursor = false;
    let (mut f, id) = set_up(config);
    add_window(&mut f, id);
    magnify_second_output(&mut f, id);

    remove_output(&mut f, 2);
    move_to(&mut f, id, 1, (300., 500.));
    button(&mut f, id, BTN_MIDDLE, ButtonState::Released);

    // The magnifier can be used on the remaining output.
    button(&mut f, id, BTN_MIDDLE, ButtonState::Pressed);
    move_to(&mut f, id, 1, (350., 520.));
    let center = f.niri().magnifier_center.borrow().clone().unwrap();
    assert_eq!(center.0, f.niri_output(1));
    button(&mut f, id, BTN_MIDDLE, ButtonState::Released);
}

#[test]
fn moving_the_magnifier_by_bind_survives_a_removed_output() {
    let mut config = Config::default();
    config.magnifier.track_cursor = false;
    let (mut f, id) = set_up(config);
    add_window(&mut f, id);
    magnify_second_output(&mut f, id);
    button(&mut f, id, BTN_MIDDLE, ButtonState::Released);

    remove_output(&mut f, 2);
    f.niri().move_magnifier_center(1., 0.);

    move_to(&mut f, id, 1, (300., 500.));
    f.niri().move_magnifier_center(1., 0.);
    let center = f.niri().magnifier_center.borrow().clone().unwrap();
    assert_eq!(center.0, f.niri_output(1));
}

#[test]
fn assigning_a_workspace_to_a_removed_output_does_nothing() {
    let (mut f, id) = set_up(Config::default());
    add_window(&mut f, id);
    let ws = f.niri().layout.active_workspace().unwrap().id();

    // A client can commit its ext-workspace request after the output is gone.
    let removed = f.niri_output(1);
    remove_output(&mut f, 1);
    f.niri_state().assign_workspace(ws, removed);

    let ws = f.niri().layout.active_workspace().unwrap();
    assert_eq!(ws.windows().count(), 1);
    assert_eq!(ws.current_output().unwrap().name(), "headless-2");
}

#[test]
fn right_click_after_the_dragged_window_closed() {
    // Before and after the window comes out of its column.
    for (distance, comes_out) in [(100., false), (300., true)] {
        let (mut f, id) = set_up(Config::default());
        let surface = add_window(&mut f, id);
        grab_active_window(&mut f, id, BTN_LEFT, (0., 0.), (10., distance));
        assert_eq!(f.niri().layout.interactive_move_is_moving(), comes_out);

        let window = f.client(id).window(&surface);
        window.attach_null();
        window.commit();
        f.double_roundtrip(id);
        assert_eq!(f.niri().layout.windows().count(), 0);

        button(&mut f, id, BTN_RIGHT, ButtonState::Pressed);
        button(&mut f, id, BTN_RIGHT, ButtonState::Released);
        button(&mut f, id, BTN_LEFT, ButtonState::Released);
        assert!(!f.niri().seat.get_pointer().unwrap().is_grabbed());
    }
}

#[test]
fn second_finger_after_the_window_dragged_in_the_overview_closed() {
    let (mut f, id) = set_up(Config::default());
    let surface = add_window(&mut f, id);
    f.niri().layout.toggle_overview();
    f.niri_complete_animations();

    let output = f.niri_output(2);
    let window = f.niri().layout.focus().unwrap().window.clone();
    // The middle of the output.
    let location = Point::from((1920. + 640., 360.));
    let pos_within_output = Point::from((640., 360.));

    let touch = f.niri().seat.add_touch();
    let serial = SERIAL_COUNTER.next_serial();
    let down = |finger: u32, micros| DownEvent {
        slot: Some(finger).into(),
        location,
        serial,
        time: InputTime::from_micros(micros),
    };
    let start_data = AnyStartData::Touch(GrabStartData {
        focus: None,
        slot: Some(1).into(),
        location,
    });
    let grab = TouchOverviewGrab::new(
        start_data,
        Duration::ZERO,
        output,
        pos_within_output,
        None,
        false,
        Some(window),
    );
    let state = f.niri_state();
    touch.down(state, None, &down(1, 1));
    touch.set_grab(state, grab, serial);
    // Holding the finger for a second picks the window up.
    let motion = MotionEvent {
        slot: Some(1).into(),
        location: location + Point::from((0., 300.)),
        time: InputTime::from_micros(1_000_000),
    };
    touch.motion(state, None, &motion);
    touch.frame(state);
    assert!(f.niri().layout.interactive_move_is_moving());

    let window = f.client(id).window(&surface);
    window.attach_null();
    window.commit();
    f.double_roundtrip(id);
    assert_eq!(f.niri().layout.windows().count(), 0);

    let state = f.niri_state();
    touch.down(state, None, &down(2, 1_000_001));
    touch.frame(state);
}
