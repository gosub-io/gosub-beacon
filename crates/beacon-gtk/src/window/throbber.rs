//! The throbber at the end of the nav toolbar: the Beacon lighthouse, its lamp sweeping
//! while the active tab loads.
//!
//! The animation is a sprite sheet of 10 x 6 cells, one frame per 50 ms. There is one sheet
//! per cell size; the widget takes the one that matches the display scale, so a frame is
//! drawn without resampling. While idle, or when GTK animations are off, it shows the
//! static lighthouse.

use gtk4::gdk_pixbuf::Pixbuf;
use gtk4::prelude::*;
use gtk4::subclass::prelude::*;
use gtk4::{gdk, glib, graphene};

/// Size of the throbber in logical pixels.
const SIZE: i32 = 32;
const COLUMNS: u32 = 10;
const ROWS: u32 = 6;
const FRAMES: u32 = COLUMNS * ROWS;
const FRAME_MS: i64 = 50;

const SHEET_1X: &str = "/io/gosub/beacon/assets/throbber-32.png";
const SHEET_2X: &str = "/io/gosub/beacon/assets/throbber-64.png";
const IDLE: &str = "/io/gosub/beacon/assets/throbber-idle.svg";

/// The frame to show `elapsed_us` microseconds after the load started.
fn frame_at(elapsed_us: i64) -> u32 {
    ((elapsed_us.max(0) / 1000 / FRAME_MS) % i64::from(FRAMES)) as u32
}

/// When the sweep running at `elapsed_us` ends: the next whole sweep, and never before the
/// first one is done.
fn sweep_end(elapsed_us: i64) -> i64 {
    let sweep = i64::from(FRAMES) * FRAME_MS * 1000;
    (elapsed_us.max(0) / sweep + 1) * sweep
}

/// Elapsed time at which to stop when loading ends at frame clock time `now`, for a sweep
/// that began at `started`. No tick yet means the first sweep has not begun to show.
fn stop_point(started: Option<i64>, now: i64) -> i64 {
    sweep_end(started.map_or(0, |started| now - started))
}

/// Column and row of `frame` in the sheet.
fn cell_of(frame: u32) -> (u32, u32) {
    (frame % COLUMNS, frame / COLUMNS)
}

mod imp {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[derive(Default)]
    pub struct Throbber {
        /// The sheet and the scale factor it was picked for.
        pub sheet: RefCell<Option<(i32, gdk::Texture)>>,
        /// The idle image and the scale factor it was rendered at.
        pub idle: RefCell<Option<(i32, gdk::Texture)>>,
        pub tick: RefCell<Option<gtk4::TickCallbackId>>,
        /// The active tab is loading. When it stops, the sweep in progress still finishes.
        pub loading: Cell<bool>,
        /// Elapsed time at which the sweep in progress when loading stopped ends.
        pub stop_at: Cell<Option<i64>>,
        /// Frame clock time of the first tick of this load.
        pub started: Cell<Option<i64>>,
        pub frame: Cell<u32>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Throbber {
        const NAME: &'static str = "BeaconThrobber";
        type Type = super::Throbber;
        type ParentType = gtk4::Widget;

        fn class_init(klass: &mut Self::Class) {
            klass.set_accessible_role(gtk4::AccessibleRole::Img);
        }
    }

    impl ObjectImpl for Throbber {
        fn constructed(&self) {
            self.parent_constructed();
            let obj = self.obj();
            obj.update_property(&[gtk4::accessible::Property::Label("Beacon")]);
            // The cached textures are for one scale; a move to another monitor redraws.
            obj.connect_scale_factor_notify(|obj| obj.queue_draw());
            // Animations switched off stop a sweep; switched on mid-load start one.
            obj.settings().connect_gtk_enable_animations_notify(glib::clone!(
                #[weak]
                obj,
                move |_| obj.set_loading(obj.imp().loading.get())
            ));
        }
    }

    impl WidgetImpl for Throbber {
        fn measure(&self, _orientation: gtk4::Orientation, _for_size: i32) -> (i32, i32, i32, i32) {
            (SIZE, SIZE, -1, -1)
        }

        fn snapshot(&self, snapshot: &gtk4::Snapshot) {
            let obj = self.obj();
            let scale = obj.scale_factor();
            let x = ((obj.width() - SIZE) / 2) as f32;
            let y = ((obj.height() - SIZE) / 2) as f32;
            let size = SIZE as f32;

            if self.tick.borrow().is_some() {
                let Some(sheet) = self.texture(&self.sheet, scale, load_sheet) else {
                    return;
                };
                let (col, row) = cell_of(self.frame.get());
                snapshot.push_clip(&graphene::Rect::new(x, y, size, size));
                snapshot.append_texture(
                    &sheet,
                    &graphene::Rect::new(
                        x - col as f32 * size,
                        y - row as f32 * size,
                        COLUMNS as f32 * size,
                        ROWS as f32 * size,
                    ),
                );
                snapshot.pop();
            } else if let Some(idle) = self.texture(&self.idle, scale, load_idle) {
                snapshot.append_texture(&idle, &graphene::Rect::new(x, y, size, size));
            }
        }
    }

    impl Throbber {
        /// The texture in `slot`, loaded again when the scale factor changed.
        fn texture(
            &self,
            slot: &RefCell<Option<(i32, gdk::Texture)>>,
            scale: i32,
            load: fn(i32) -> Option<gdk::Texture>,
        ) -> Option<gdk::Texture> {
            let mut slot = slot.borrow_mut();
            if slot.as_ref().is_none_or(|(s, _)| *s != scale) {
                *slot = load(scale).map(|texture| (scale, texture));
            }
            slot.as_ref().map(|(_, texture)| texture.clone())
        }
    }

    fn load_sheet(scale: i32) -> Option<gdk::Texture> {
        let path = if scale >= 2 { SHEET_2X } else { SHEET_1X };
        Some(gdk::Texture::from_resource(path))
    }

    fn load_idle(scale: i32) -> Option<gdk::Texture> {
        let px = SIZE * scale;
        let pixbuf = Pixbuf::from_resource_at_scale(IDLE, px, px, true).ok()?;
        #[allow(deprecated)]
        Some(gdk::Texture::for_pixbuf(&pixbuf))
    }
}

glib::wrapper! {
    pub struct Throbber(ObjectSubclass<imp::Throbber>)
        @extends gtk4::Widget,
        @implements gtk4::Accessible, gtk4::Buildable, gtk4::ConstraintTarget;
}

impl Throbber {
    /// Animate while `loading`, show the idle lighthouse otherwise. A sweep that has started
    /// always runs to its end, so a page that loads in a few milliseconds still gets one full
    /// sweep. With GTK animations off it stays idle.
    pub fn set_loading(&self, loading: bool) {
        let imp = self.imp();
        imp.loading.set(loading);
        if !self.settings().is_gtk_enable_animations() {
            if let Some(id) = imp.tick.take() {
                id.remove();
            }
            self.set_tooltip_text(None);
            self.queue_draw();
            return;
        }
        self.set_tooltip_text(loading.then_some("Loading"));
        if !loading {
            // Fix the end now, not on the next tick: that tick may already be in the next sweep.
            if imp.tick.borrow().is_some() && imp.stop_at.get().is_none() {
                let now = self.frame_clock().map_or(0, |clock| clock.frame_time());
                imp.stop_at.set(Some(stop_point(imp.started.get(), now)));
            }
            return;
        }
        // Loading again before the sweep ended: keep going.
        imp.stop_at.set(None);
        if imp.tick.borrow().is_some() {
            return;
        }
        imp.started.set(None);
        imp.frame.set(0);
        let id = self.add_tick_callback(|obj, clock| {
            let imp = obj.imp();
            let now = clock.frame_time();
            let started = imp.started.get().unwrap_or(now);
            imp.started.set(Some(started));
            let elapsed = now - started;
            if imp.stop_at.get().is_some_and(|end| elapsed >= end) {
                imp.tick.take();
                imp.stop_at.set(None);
                obj.queue_draw();
                return glib::ControlFlow::Break;
            }
            let frame = frame_at(elapsed);
            if frame != imp.frame.get() {
                imp.frame.set(frame);
                obj.queue_draw();
            }
            glib::ControlFlow::Continue
        });
        imp.tick.replace(Some(id));
        self.queue_draw();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_step_every_50_ms_and_wrap() {
        assert_eq!(frame_at(0), 0);
        assert_eq!(frame_at(49_999), 0);
        assert_eq!(frame_at(50_000), 1);
        assert_eq!(frame_at(59 * 50_000), 59);
        assert_eq!(frame_at(60 * 50_000), 0);
        // A clock that steps back does not index outside the sheet.
        assert_eq!(frame_at(-1), 0);
    }

    #[test]
    fn a_sweep_runs_to_its_end() {
        // A load that ends at once still gets the whole first sweep of 3 s.
        assert_eq!(sweep_end(0), 3_000_000);
        assert_eq!(sweep_end(10_000), 3_000_000);
        // One that ends midway through a later sweep finishes that sweep.
        assert_eq!(sweep_end(4_200_000), 6_000_000);
        // Right on the boundary the next sweep has begun, so it runs too.
        assert_eq!(sweep_end(3_000_000), 6_000_000);
    }

    #[test]
    fn the_stop_point_is_taken_when_loading_ends() {
        // Ended 10 ms before the first sweep's end: that sweep is the last.
        assert_eq!(stop_point(Some(1_000_000), 3_990_000), 3_000_000);
        // Ended before the first tick: the whole first sweep still runs.
        assert_eq!(stop_point(None, 5_000_000), 3_000_000);
    }

    #[test]
    fn cells_run_row_by_row() {
        assert_eq!(cell_of(0), (0, 0));
        assert_eq!(cell_of(9), (9, 0));
        assert_eq!(cell_of(10), (0, 1));
        assert_eq!(cell_of(59), (9, 5));
    }
}
