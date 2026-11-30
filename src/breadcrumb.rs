use std::{ops::Range, path::PathBuf, rc::Rc, sync::Once};

use cocoa::{
    base::{BOOL, NO, YES, id, nil},
    foundation::{NSPoint, NSRect, NSString},
};
use gpui::{
    AnyElement, App, AvailableSpace, Bounds, Element, ElementId, ExternalPaths, FontWeight,
    GlobalElementId, InspectorElementId, IntoElement, LayoutId, Pixels, Point, SharedString, Style,
    TextRun, WeakEntity, Window, div, point, prelude::*, px, relative, rgb,
};
use objc::{
    class,
    declare::ClassDecl,
    msg_send,
    rc::StrongPtr,
    runtime::{Class, Object, Sel},
    sel, sel_impl,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::{
    FileBrowser, native_icons,
    ui::{self, dp, radius},
};

const HEIGHT: f32 = 24.;
const SIDE_PADDING: f32 = 6.;
const CHEVRON: f32 = 10.;
const SEPARATOR: f32 = 14.;

type Segment = (SharedString, PathBuf);

/// Fits whole breadcrumb segments to the space left by the path bar controls.
pub(super) struct Breadcrumb {
    segments: Rc<[Segment]>,
    current: usize,
    focused: bool,
    pane: u64,
    browser: WeakEntity<FileBrowser>,
}

impl Breadcrumb {
    pub(super) fn new(
        segments: Vec<(String, PathBuf)>,
        current: usize,
        focused: bool,
        pane: u64,
        browser: WeakEntity<FileBrowser>,
    ) -> Self {
        Self {
            segments: segments
                .into_iter()
                .map(|(label, path)| {
                    let label = if label.contains(['\n', '\r', '\t']) {
                        label.replace(['\n', '\r', '\t'], " ")
                    } else {
                        label
                    };
                    (label.into(), path)
                })
                .collect(),
            current,
            focused,
            pane,
            browser,
        }
    }

    fn segment(&self, index: usize, width: Pixels, padding: Pixels) -> impl IntoElement {
        let (label, path) = &self.segments[index];
        let target = path.clone();
        let path = path.clone();
        let drop_browser = self.browser.clone();
        let click_browser = self.browser.clone();
        div()
            .id(("path-segment", index))
            .flex()
            .items_center()
            .w(width)
            .h(dp(HEIGHT))
            .px(padding)
            .min_w_0()
            .rounded(dp(radius::SM))
            .cursor_pointer()
            .hover(|segment| segment.bg(rgb(0x252525)))
            .text_color(rgb(match index.cmp(&self.current) {
                std::cmp::Ordering::Equal if self.focused => 0xeeeeee,
                std::cmp::Ordering::Equal => 0xbbbbbb,
                std::cmp::Ordering::Greater => 0x666666,
                std::cmp::Ordering::Less => 0xaaaaaa,
            }))
            .when(index == self.current, |segment| {
                segment.font_weight(FontWeight::MEDIUM)
            })
            .flex_shrink_0()
            .drag_over::<ExternalPaths>(|segment, _, _, _| segment.bg(rgb(0x1d4f7d)))
            .on_drop(move |paths: &ExternalPaths, _, cx| {
                let _ = drop_browser.update(cx, |this, cx| {
                    this.drop_files(paths.paths().to_vec(), target.clone(), cx);
                });
            })
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                let _ = click_browser.update(cx, |this, cx| {
                    this.navigate(path.clone(), window, cx);
                });
            })
            .child(div().min_w_0().truncate().child(label.clone()))
    }

    fn overflow(&self, hidden: usize, bounds: Bounds<Pixels>, width: Pixels) -> impl IntoElement {
        let segments = self.segments.clone();
        let browser = self.browser.clone();
        let pane = self.pane;
        let current = self.current;
        div()
            .id("path-ancestors")
            .w(width)
            .h(dp(HEIGHT))
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .rounded(dp(radius::SM))
            .text_color(rgb(0xaaaaaa))
            .cursor_pointer()
            .hover(|button| button.bg(rgb(0x252525)))
            .tooltip(ui::tooltip("Show parent folders"))
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                let anchor = point(
                    bounds.left(),
                    bounds.center().y + dp(HEIGHT / 2.).to_pixels(window.rem_size()),
                );
                let Some(anchor) = screen_point(window, anchor) else {
                    return;
                };
                let segments = segments.clone();
                let _ = browser.update(cx, |_, cx| {
                    // AppKit tracks the menu in a nested event loop. Open it
                    // after the click handler releases GPUI's app borrow.
                    cx.spawn_in(window, async move |this, cx| {
                        let Some(index) = choose_ancestor(&segments[..hidden], anchor) else {
                            return;
                        };
                        let _ = this.update_in(cx, |this, window, cx| {
                            let tab = &this.tabs[this.active_tab];
                            if tab.id == pane && tab.location == segments[current].1 {
                                this.navigate(segments[index].1.clone(), window, cx);
                            }
                        });
                    })
                    .detach();
                });
            })
            .child("…")
    }
}

impl IntoElement for Breadcrumb {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

impl Element for Breadcrumb {
    type RequestLayoutState = ();
    type PrepaintState = AnyElement;

    fn id(&self) -> Option<ElementId> {
        Some("breadcrumbs".into())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let mut style = Style {
            flex_grow: 1.,
            flex_shrink: 1.,
            ..Default::default()
        };
        style.min_size.width = px(0.).into();
        style.size.height = relative(1.).into();
        style.margin.left = dp(6.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let rem = window.rem_size();
        let text_style = window.text_style();
        let font_size = text_style.font_size.to_pixels(rem);
        let width = bounds.size.width;
        let padding = dp(SIDE_PADDING).to_pixels(rem);
        let separator = dp(SEPARATOR).to_pixels(rem);
        let overflow = dp(HEIGHT).to_pixels(rem).min(width / 2.);
        let overflow_separator = if width >= overflow + separator + dp(HEIGHT).to_pixels(rem) {
            separator
        } else {
            px(0.)
        };
        let measure = |index: usize| {
            let label = &self.segments[index].0;
            let mut font = text_style.font();
            if index == self.current {
                font.weight = FontWeight::MEDIUM;
            }
            let run = TextRun {
                len: label.len(),
                font,
                color: text_style.color,
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            window
                .text_system()
                .layout_line(label, font_size, &[run], None)
                .width
                .ceil()
                + padding * 2.
        };
        let visible = visible_range(
            self.current,
            self.segments.len(),
            width,
            separator,
            overflow + overflow_separator,
            measure,
        );
        let first = visible.start;
        let current_budget = if first > 0 {
            width - overflow - overflow_separator
        } else {
            width
        };
        let mut row = div().size_full().flex().items_center().overflow_hidden();
        if first > 0 {
            row = row.child(self.overflow(first, bounds, overflow));
        }
        for index in visible {
            if index > first || (first > 0 && overflow_separator > px(0.)) {
                row = row.child(
                    div()
                        .w(separator)
                        .flex()
                        .flex_shrink_0()
                        .justify_center()
                        .child(native_icons::symbol("chevron.right", CHEVRON)),
                );
            }
            let natural_width = measure(index);
            let segment_width = if index == self.current {
                natural_width.min(current_budget)
            } else {
                natural_width
            };
            let padding = if segment_width < natural_width {
                padding.min(segment_width / 6.)
            } else {
                padding
            };
            row = row.child(self.segment(index, segment_width, padding));
        }
        let mut row = row.into_any_element();
        row.prepaint_as_root(
            bounds.origin,
            bounds.size.map(AvailableSpace::Definite),
            window,
            cx,
        );
        row
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        row: &mut AnyElement,
        window: &mut Window,
        cx: &mut App,
    ) {
        row.paint(window, cx);
    }
}

fn visible_range(
    current: usize,
    count: usize,
    width: Pixels,
    separator: Pixels,
    overflow: Pixels,
    measure: impl Fn(usize) -> Pixels,
) -> Range<usize> {
    let mut remaining = width - measure(current);
    let mut start = current;
    while start > 0 {
        let cost = measure(start - 1) + separator;
        if cost > remaining {
            break;
        }
        remaining -= cost;
        start -= 1;
    }
    if start > 0 {
        // Make room for the overflow button only when some ancestors are hidden.
        remaining -= overflow;
        while start < current && remaining < px(0.) {
            remaining += measure(start) + separator;
            start += 1;
        }
    }
    let mut end = current + 1;
    while end < count {
        let cost = measure(end) + separator;
        if cost > remaining {
            break;
        }
        remaining -= cost;
        end += 1;
    }
    start..end
}

fn screen_point(window: &Window, anchor: Point<Pixels>) -> Option<NSPoint> {
    let handle = HasWindowHandle::window_handle(window).ok()?;
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return None;
    };
    // SAFETY: The live window handle gives us its AppKit view on the main thread.
    unsafe {
        let view: id = handle.ns_view.as_ptr().cast();
        let window: id = msg_send![view, window];
        if window == nil {
            return None;
        }
        let bounds: NSRect = msg_send![view, bounds];
        let flipped: BOOL = msg_send![view, isFlipped];
        let y = f64::from(f32::from(anchor.y));
        let local = NSPoint::new(
            bounds.origin.x + f64::from(f32::from(anchor.x)),
            bounds.origin.y
                + if flipped == YES {
                    y
                } else {
                    bounds.size.height - y
                },
        );
        let base: NSPoint = msg_send![view, convertPoint: local toView: nil];
        Some(msg_send![window, convertPointToScreen: base])
    }
}

/// Lets AppKit handle scrolling, dismissal, and keyboard navigation.
fn choose_ancestor(ancestors: &[Segment], anchor: NSPoint) -> Option<usize> {
    const TARGET: &str = "FiletreeBreadcrumbMenuTarget";
    static REGISTER: Once = Once::new();
    // SAFETY: Runs on the main queue. The menu target and its index ivar live
    // through synchronous menu tracking and are used only on this thread.
    unsafe {
        REGISTER.call_once(|| {
            if let Some(mut decl) = ClassDecl::new(TARGET, class!(NSObject)) {
                decl.add_ivar::<isize>("chosenTag");
                decl.add_method(
                    sel!(chooseAncestor:),
                    choose_item as extern "C" fn(&mut Object, Sel, id),
                );
                decl.register();
            }
        });
        let target_class = Class::get(TARGET)?;
        let target = StrongPtr::new(msg_send![target_class, new]);
        let menu = StrongPtr::new(msg_send![class!(NSMenu), new]);
        let _: () = msg_send![*menu, setAutoenablesItems: NO];
        let empty = StrongPtr::new(NSString::alloc(nil).init_str(""));
        for (index, (label, _)) in ancestors.iter().enumerate().rev() {
            let title = StrongPtr::new(NSString::alloc(nil).init_str(label));
            let item: id = msg_send![*menu, addItemWithTitle: *title
                action: sel!(chooseAncestor:) keyEquivalent: *empty];
            let _: () = msg_send![item, setTarget: *target];
            let _: () = msg_send![item, setTag: index as isize + 1];
        }
        let selected: BOOL = msg_send![*menu, popUpMenuPositioningItem: nil
            atLocation: anchor inView: nil];
        if selected != YES {
            return None;
        }
        let tag = *(*target).as_ref()?.get_ivar::<isize>("chosenTag");
        usize::try_from(tag - 1)
            .ok()
            .filter(|i| *i < ancestors.len())
    }
}

extern "C" fn choose_item(target: &mut Object, _: Sel, item: id) {
    // SAFETY: NSMenu invokes this action with one of its tagged items.
    unsafe {
        let tag: isize = msg_send![item, tag];
        target.set_ivar("chosenTag", tag);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_paths_keep_the_current_folder_and_the_nearest_parents_that_fit() {
        let fit = |width| visible_range(85, 86, px(width), px(14.), px(38.), |_| px(60.));
        assert_eq!(fit(320.), 82..86);
        assert_eq!(fit(172.), 84..86);
        assert_eq!(fit(171.), 85..86);
        assert_eq!(fit(45.), 85..86);
    }

    #[test]
    fn all_visible_parents_need_no_overflow_button_and_take_priority_over_history() {
        let fit = |width| visible_range(2, 5, px(width), px(14.), px(38.), |_| px(60.));
        assert_eq!(fit(208.), 0..3);
        assert_eq!(fit(282.), 0..4);
    }
}
