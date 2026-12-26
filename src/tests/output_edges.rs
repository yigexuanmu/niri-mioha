//! The edges of outputs whose size isn't a whole number of logical pixels.

use client::ClientId;
use niri_config::Config;
use smithay::backend::input::KeyState;
use smithay::output::{Mode, Output, Scale};
use smithay::utils::{Logical, Point};
use wayland_client::protocol::wl_pointer::ButtonState;

use super::grid_input::press_key;
use super::*;

const BTN_LEFT: u32 = 0x110;

/// Does this on outputs of different sizes and scales.
pub(super) fn for_different_outputs(f: &mut Fixture, mut run: impl FnMut(&mut Fixture, &str)) {
    for scale in [1., 1.1, 1.25, 1.3, 1.4, 1.5, 1.7, 1.75] {
        for size in [(1920, 1200), (2560, 1440), (1366, 768)] {
            let output = f.niri_output(1);
            let mode = Mode {
                size: size.into(),
                refresh: 60_000,
            };
            output.change_current_state(Some(mode), None, Some(Scale::Fractional(scale)), None);
            f.niri().output_resized(&output);
            run(f, &format!("{size:?} at scale {scale}"));
        }
    }
}

/// Returns the outermost positions that the pointer can reach: at the start, in the middle and at
/// the end of each edge.
pub(super) fn outermost_positions(f: &mut Fixture, output: &Output) -> Vec<Point<f64, Logical>> {
    let geo = f.niri().global_space.output_geometry(output).unwrap();
    let along = |loc: i32, len: i32| {
        let (loc, end) = (f64::from(loc), f64::from(loc + len));
        [loc, (loc + end) / 2., end.next_down()]
    };
    let xs = along(geo.loc.x, geo.size.w);
    let ys = along(geo.loc.y, geo.size.h);
    let mut positions = Vec::new();
    for (i, x) in xs.into_iter().enumerate() {
        for (j, y) in ys.into_iter().enumerate() {
            if (i, j) != (1, 1) {
                positions.push(Point::from((x, y)));
            }
        }
    }
    positions
}

fn set_up() -> (Fixture, ClientId) {
    let mut config = Config::default();
    config.gestures.hot_corners.off = true;
    let mut f = Fixture::with_config(config);
    f.add_output(1, (1920, 1200));

    let id = f.add_client();
    let window = f.client(id).create_window();
    let surface = window.surface.clone();
    window.commit();
    f.roundtrip(id);

    let window = f.client(id).window(&surface);
    window.attach_new_buffer();
    window.set_size(300, 200);
    window.ack_last_and_commit();
    f.double_roundtrip(id);
    f.niri_complete_animations();
    (f, id)
}

fn button(f: &mut Fixture, id: ClientId, state: ButtonState) {
    let pointer = f.client(id).state.virtual_pointer();
    pointer.button(0, BTN_LEFT, state);
    pointer.frame();
    f.double_roundtrip(id);
}

#[test]
fn window_dropped_at_the_edge_stays_on_its_workspace() {
    let (mut f, id) = set_up();
    for_different_outputs(&mut f, |f, info| {
        let output = f.niri_output(1);
        for pos in outermost_positions(f, &output) {
            f.niri_complete_animations();
            let layout = &f.niri().layout;
            let ws = layout.active_workspace().unwrap();
            let (tile, tile_pos, _) = ws.tiles_with_render_positions().next().unwrap();
            let grab_pos = tile_pos + tile.tile_size().downscale(2.).to_point();

            f.niri_state().move_cursor(grab_pos);
            press_key(f, "LWIN", KeyState::Pressed);
            button(f, id, ButtonState::Pressed);
            press_key(f, "LWIN", KeyState::Released);
            // The window only comes off its column when it's dragged far enough.
            let size = f.niri().global_space.output_geometry(&output).unwrap().size;
            let far_away = size.to_f64().to_point().upscale(0.9);
            f.niri_state().move_cursor(far_away);
            f.niri_state().move_cursor(pos);
            assert!(f.niri().layout.interactive_move_is_moving(), "{info}");
            button(f, id, ButtonState::Released);

            let mut workspaces = f.niri().layout.workspaces();
            let (_, idx, _) = workspaces.find(|(_, _, ws)| ws.has_windows()).unwrap();
            assert_eq!(idx, 0, "{info}, dropped at {pos:?}");
        }
    });
}

#[test]
fn workspace_reaches_the_edges() {
    let (mut f, _) = set_up();
    for_different_outputs(&mut f, |f, info| {
        let output = f.niri_output(1);
        for pos in outermost_positions(f, &output) {
            let (found, _) = f.niri().output_under(pos).unwrap();
            assert_eq!(*found, output);
            let under = f.niri().workspace_under(false, pos);
            assert!(under.is_some(), "{info}, at {pos:?}");
        }
    });
}
