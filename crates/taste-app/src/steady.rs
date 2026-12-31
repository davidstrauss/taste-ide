//! **A widget that is never given less than the height it wants.**
//!
//! A `GtkListView` gives a row its MINIMUM height, and a picture that can
//! shrink has a minimum of nothing: a chat answer's pictures were read,
//! decoded, and drawn 0px tall (2026-12-31). The editor's preview asks its
//! viewport for natural heights instead (`editor.rs`, `preview_viewport`);
//! a transcript's rows cannot ask their list for that one at a time, so
//! what can shrink stands in one of these there: its minimum height is its
//! natural height at the width it is given, up to a most.
//!
//! Asked with no width, its minimum stays the child's own. GTK takes that
//! answer for the least the widget is at ANY width, and a horizontal box
//! holds its row to it whatever the width comes to be: a screenshot's
//! height at its full size there, and a row of small pictures stood 500px
//! taller than they were (`gtk_box_layout_compute_opposite_size_for_size`).

use gtk::glib;
use gtk::prelude::*;
use gtk::subclass::prelude::*;

mod imp {
    use super::*;
    use std::cell::Cell;

    #[derive(Default)]
    pub struct Steady {
        /// The most it is tall, or 0 for as tall as the child wants.
        pub(super) tallest: Cell<i32>,
        /// The most it asks to be wide, or 0 for as wide as the child wants.
        pub(super) widest: Cell<i32>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Steady {
        const NAME: &'static str = "TasteSteady";
        type Type = super::Steady;
        type ParentType = gtk::Widget;
    }

    impl ObjectImpl for Steady {
        fn dispose(&self) {
            while let Some(child) = self.obj().first_child() {
                child.unparent();
            }
        }
    }

    impl WidgetImpl for Steady {
        fn request_mode(&self) -> gtk::SizeRequestMode {
            gtk::SizeRequestMode::HeightForWidth
        }

        fn measure(&self, orientation: gtk::Orientation, for_size: i32) -> (i32, i32, i32, i32) {
            let Some(child) = self.obj().first_child() else {
                return (0, 0, -1, -1);
            };
            if orientation == gtk::Orientation::Horizontal {
                // Its width whatever the height: the height follows it.
                let (min, natural, _, _) = child.measure(orientation, -1);
                let natural = match self.widest.get() {
                    0 => natural,
                    most => natural.min(most).max(min),
                };
                return (min, natural, -1, -1);
            }
            let (min, natural, _, _) = child.measure(orientation, for_size);
            let height = match self.tallest.get() {
                0 => natural,
                // Never under what the child cannot go below: words, when
                // the picture could not be read.
                most => natural.min(most).max(min),
            };
            (if for_size < 0 { min } else { height }, height, -1, -1)
        }

        fn size_allocate(&self, width: i32, height: i32, baseline: i32) {
            if let Some(child) = self.obj().first_child() {
                child.allocate(width, height, baseline, None);
            }
        }
    }
}

glib::wrapper! {
    pub struct Steady(ObjectSubclass<imp::Steady>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl Steady {
    /// `child`, at the height it wants, and no more than `tallest` of it.
    pub fn new(child: &impl IsA<gtk::Widget>, tallest: Option<i32>) -> Self {
        let steady: Self = glib::Object::builder().build();
        steady.imp().tallest.set(tallest.unwrap_or(0));
        child.set_parent(&steady);
        steady
    }

    /// `child`, wanting no more than `widest` across. An `AdwClamp` does
    /// that too, but with no width given it answers with the child's height
    /// at the clamp's own width, which a box around it takes as a floor.
    pub fn no_wider(child: &impl IsA<gtk::Widget>, widest: i32) -> Self {
        let steady = Self::new(child, None);
        steady.imp().widest.set(widest);
        steady
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A picture's minimum height is its height at the width it is given,
    /// up to the most: what a list's row is given.
    #[test]
    fn a_pictures_least_height_is_the_one_it_wants() {
        crate::gtk_test::on_gtk_thread("steady height: no display — skipped", || {
            let picture = || {
                gtk::Picture::builder()
                    .paintable(&gtk::gdk::Paintable::new_empty(1280, 640))
                    .content_fit(gtk::ContentFit::ScaleDown)
                    .can_shrink(true)
                    .build()
            };
            let tall = |widget: &gtk::Widget, width| {
                let (min, natural, _, _) = widget.measure(gtk::Orientation::Vertical, width);
                (min, natural)
            };
            assert_eq!(tall(picture().upcast_ref(), 320).0, 0, "why this exists");
            let steady = Steady::new(&picture(), None);
            assert_eq!(tall(steady.upcast_ref(), 320), (160, 160));
            assert_eq!(steady.measure(gtk::Orientation::Horizontal, -1).0, 0);
            // The least at any width, with none given; and a horizontal
            // box around it, as a transcript's row is, no taller.
            assert_eq!(tall(steady.upcast_ref(), -1).0, 0);
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
            steady.set_hexpand(true);
            row.append(&steady);
            assert_eq!(tall(row.upcast_ref(), 320).0, 160);
            let capped = Steady::new(&picture(), Some(100));
            assert_eq!(tall(capped.upcast_ref(), 320), (100, 100));
        });
    }
}
