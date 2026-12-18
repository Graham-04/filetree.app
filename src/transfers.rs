use std::{
    ops::Range,
    path::PathBuf,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use gpui::{
    Context, IntoElement, MouseButton, PathBuilder, Pixels, Window, canvas, div, point, prelude::*,
    px, rgb, uniform_list,
};

use crate::{
    FileBrowser, SEARCH_CLOSED, SEARCH_OPEN, TAB_ROW_END,
    file_list::format_size,
    file_ops::{self, Transfer},
    native_icons,
    ui::{dp, radius, text_size},
};

pub(super) const BUTTON_WIDTH: f32 = 32.;
const ROW_HEIGHT: f32 = 46.;
const HEADER_HEIGHT: f32 = 36.;
const INSET: f32 = 12.;
#[cfg(any(debug_assertions, feature = "dev-tools"))]
const SIMULATION_STAGGER: Duration = Duration::from_secs(4);
#[cfg(any(debug_assertions, feature = "dev-tools"))]
const SIMULATION_DURATION: Duration = Duration::from_secs(12);

pub(super) enum Status {
    Queued,
    Preparing { copy: bool },
    Transferring { copy: bool, total: Option<u64> },
    Finalizing,
    Cancelling,
    Cancelled,
    Done { copy: bool },
    Skipped,
    Failed(String),
    NeedsReview(String),
}

impl Status {
    fn can_cancel(&self) -> bool {
        matches!(
            self,
            Self::Queued | Self::Preparing { .. } | Self::Transferring { .. }
        )
    }

    fn cancelled(&self) -> bool {
        matches!(self, Self::Cancelling | Self::Cancelled)
    }
}

pub(super) struct Item {
    pub source: PathBuf,
    pub folder: PathBuf,
    pub mode: Transfer,
    status: Mutex<Status>,
    bytes: AtomicU64,
}

impl Item {
    pub fn new(source: PathBuf, folder: PathBuf, mode: Transfer) -> Self {
        Self {
            source,
            folder,
            mode,
            status: Mutex::new(Status::Queued),
            bytes: AtomicU64::new(0),
        }
    }

    pub fn name(&self) -> std::borrow::Cow<'_, str> {
        self.source
            .file_name()
            .unwrap_or(self.source.as_os_str())
            .to_string_lossy()
    }

    fn status(&self) -> std::sync::MutexGuard<'_, Status> {
        self.status.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn advance(&self, next: Status) -> bool {
        let mut status = self.status();
        if status.cancelled() {
            return false;
        }
        *status = next;
        true
    }

    /// Records a worker's result, acknowledging a pending cancellation first.
    pub fn finish(&self, result: Status) -> bool {
        let mut status = self.status();
        let completed = !status.cancelled();
        *status = if completed { result } else { Status::Cancelled };
        completed
    }

    pub fn is_cancelled(&self) -> bool {
        self.status().cancelled()
    }

    pub(super) fn cancel(&self) {
        let mut status = self.status();
        if status.can_cancel() {
            *status = if matches!(*status, Status::Queued) {
                Status::Cancelled
            } else {
                Status::Cancelling
            };
        }
    }

    pub fn set_bytes(&self, bytes: u64) {
        self.bytes.fetch_max(bytes, Ordering::Relaxed);
    }

    fn fraction(&self, status: &Status) -> f32 {
        match status {
            Status::Transferring {
                total: Some(total), ..
            } if *total != 0 => {
                (self.bytes.load(Ordering::Relaxed) as f64 / *total as f64).min(1.) as f32
            }
            Status::Done { .. } | Status::Skipped | Status::Cancelled | Status::Finalizing => 1.,
            _ => 0.,
        }
    }

    fn label(&self, status: &Status) -> String {
        match status {
            Status::Queued => "Queued".into(),
            Status::Preparing { copy: true } => "Preparing copy…".into(),
            Status::Preparing { copy: false } => "Preparing move…".into(),
            Status::Transferring { copy, total } => {
                let bytes = self.bytes.load(Ordering::Relaxed);
                match total {
                    Some(total) if *total > 0 => format!(
                        "{} / {}",
                        format_size(bytes.min(*total)),
                        format_size(*total)
                    ),
                    _ if bytes > 0 => format_size(bytes),
                    _ if *copy => "Copying…".into(),
                    _ => "Moving…".into(),
                }
            }
            Status::Finalizing => "Finishing…".into(),
            Status::Cancelling => "Cancelling…".into(),
            Status::Cancelled => "Cancelled".into(),
            Status::Done { .. } => "Done".into(),
            Status::NeedsReview(_) => "Check Item".into(),
            Status::Skipped => "Skipped".into(),
            Status::Failed(_) => "Failed".into(),
        }
    }
}

/// Runs on a background executor. Only the alert itself goes to AppKit.
pub(super) async fn run(items: Vec<Arc<Item>>) -> Option<crate::undo::Change> {
    let mut placed = Vec::new();
    let mut apply_all = None;
    let count = items.len();
    for (index, item) in items.into_iter().enumerate() {
        let result = async {
            let decision = if let Some(conflict) = file_ops::conflict(&item)? {
                let choice = if let Some(choice) = apply_all {
                    choice
                } else {
                    let detail = conflict.description(&item);
                    if item.is_cancelled() {
                        return Ok(None);
                    }
                    let (choice, all) = crate::native_file_menu::resolve_conflict(
                        item.name().into_owned(),
                        detail,
                        index + 1 < count,
                    )
                    .await?;
                    if all {
                        apply_all = Some(choice);
                    }
                    choice
                };
                Some((conflict, choice))
            } else {
                None
            };
            file_ops::transfer(&item, decision)
        }
        .await;
        match result {
            Ok(Some(entry)) => {
                item.finish(Status::Done { copy: entry.copied });
                placed.push(entry);
            }
            Ok(None) => {
                item.finish(Status::Skipped);
            }
            Err(error) => {
                let message = format!("{error:#}");
                item.finish(if error.is::<file_ops::TransferReview>() {
                    Status::NeedsReview(message)
                } else {
                    Status::Failed(message)
                });
            }
        }
    }
    crate::undo::Change::transferred(placed)
}

#[derive(Default)]
struct Summary {
    copied: usize,
    moved: usize,
    skipped: usize,
    cancelled: usize,
    failed: usize,
    review: usize,
}

impl Summary {
    fn add(&mut self, item: &Item) {
        match *item.status() {
            Status::Done { copy: true } => self.copied += 1,
            Status::Done { copy: false } => self.moved += 1,
            Status::Skipped => self.skipped += 1,
            Status::Cancelled => self.cancelled += 1,
            Status::Failed(_) => self.failed += 1,
            Status::NeedsReview(_) => self.review += 1,
            _ => {}
        }
    }

    fn label(&self) -> String {
        [
            (self.copied, "copied"),
            (self.moved, "moved"),
            (self.skipped, "skipped"),
            (self.cancelled, "cancelled"),
            (self.failed, "failed"),
            (self.review, "to check"),
        ]
        .into_iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, label)| format!("{n} {label}"))
        .collect::<Vec<_>>()
        .join(" · ")
    }
}

struct Batch {
    id: u64,
    started: Instant,
    finished: bool,
    summary: Summary,
    items: Vec<Arc<Item>>,
}

#[derive(Default)]
pub(super) struct Transfers {
    batches: Vec<Batch>,
    next_id: u64,
    pub open: bool,
    expanded: Option<Arc<Item>>,
    #[cfg(any(debug_assertions, feature = "dev-tools"))]
    simulating: bool,
}

impl Transfers {
    const SHOW_DELAY: Duration = Duration::from_millis(300);

    #[cfg(any(debug_assertions, feature = "dev-tools"))]
    pub fn simulate(&mut self, cx: &mut Context<FileBrowser>) {
        self.open = true;
        cx.notify();
        if self.simulating {
            return;
        }
        let items = [
            ("Photos", true, 1_200_000_000),
            ("Project Archive", false, 3_600_000_000),
            ("Footage", true, 2_400_000_000),
        ]
        .map(|(name, copy, total)| {
            (
                Arc::new(Item::new(name.into(), PathBuf::new(), Transfer::Copy)),
                copy,
                total,
            )
        });
        let batch = self.start(items.iter().map(|(item, _, _)| item.clone()).collect());
        self.simulating = true;
        let started = Instant::now();
        let worker = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            loop {
                let elapsed = started.elapsed();
                let mut finished = true;
                for (index, (item, copy, total)) in items.iter().enumerate() {
                    let age = elapsed.checked_sub(SIMULATION_STAGGER * index as u32);
                    finished &= advance_simulation(item, *copy, *total, age);
                }
                let updated = this.update(cx, |this, cx| {
                    if finished {
                        this.transfers.simulating = false;
                        this.transfers.finish(batch);
                    }
                    cx.notify();
                });
                if finished || updated.is_err() {
                    break;
                }
                worker.timer(Duration::from_millis(100)).await;
            }
        })
        .detach();
    }

    pub fn start(&mut self, items: Vec<Arc<Item>>) -> u64 {
        if !self.active() {
            self.batches
                .retain(|batch| batch.summary.failed + batch.summary.review > 0);
        }
        let id = self.next_id;
        self.next_id += 1;
        self.batches.push(Batch {
            id,
            started: Instant::now(),
            finished: false,
            summary: Summary::default(),
            items,
        });
        id
    }

    pub fn finish(&mut self, id: u64) {
        if let Some(batch) = self.batches.iter_mut().find(|batch| batch.id == id) {
            batch.finished = true;
            batch.summary = Summary::default();
            for item in &batch.items {
                batch.summary.add(item);
            }
        }
    }

    pub fn expire(&mut self, id: u64) {
        if !self.open {
            self.clear_finished(Some(id));
        }
    }

    pub fn take_failed(&mut self) -> Vec<Arc<Item>> {
        self.expanded = None;
        let mut retry = Vec::new();
        for batch in self.batches.iter_mut().filter(|batch| batch.finished) {
            batch.items.retain(|item| {
                if matches!(*item.status(), Status::Failed(_)) {
                    retry.push(Arc::new(Item::new(
                        item.source.clone(),
                        item.folder.clone(),
                        item.mode,
                    )));
                    batch.summary.failed -= 1;
                    return false;
                }
                true
            });
        }
        self.batches.retain(|batch| !batch.items.is_empty());
        retry
    }

    pub fn close(&mut self) {
        self.expanded = None;
        self.open = false;
        self.clear_finished(None);
    }

    fn clear_finished(&mut self, id: Option<u64>) {
        for batch in self
            .batches
            .iter_mut()
            .filter(|batch| batch.finished && id.is_none_or(|id| id == batch.id))
        {
            batch.items.retain(|item| {
                matches!(*item.status(), Status::Failed(_) | Status::NeedsReview(_))
            });
        }
        self.batches.retain(|batch| !batch.items.is_empty());
    }

    pub fn dismiss_finished(&mut self) {
        self.expanded = None;
        self.batches.retain(|batch| !batch.finished);
        self.open = !self.batches.is_empty();
    }

    pub fn visible(&self) -> bool {
        self.open
            || self.batches.iter().any(|batch| {
                if batch.finished {
                    batch.summary.failed + batch.summary.review > 0
                        || batch.items.len() > 1
                        || batch.started.elapsed() >= Self::SHOW_DELAY
                } else {
                    batch.started.elapsed() >= Self::SHOW_DELAY
                }
            })
    }

    fn has_finished(&self) -> bool {
        self.batches.iter().any(|batch| batch.finished)
    }

    pub(super) fn uses_volume(&self, volume: &std::path::Path) -> bool {
        self.batches
            .iter()
            .filter(|batch| !batch.finished)
            .flat_map(|batch| &batch.items)
            .any(|item| item.source.starts_with(volume) || item.folder.starts_with(volume))
    }

    pub(super) fn disconnected(&mut self, volume: &std::path::Path) {
        for batch in &mut self.batches {
            for item in &batch.items {
                if item.source.starts_with(volume) || item.folder.starts_with(volume) {
                    item.cancel();
                    // A different disk can mount at this path. Don't replay old jobs there.
                    let mut status = item.status();
                    if let Status::Failed(reason) = &*status {
                        *status = Status::NeedsReview(format!("Disk disconnected. {reason}"));
                        if batch.finished {
                            batch.summary.failed -= 1;
                            batch.summary.review += 1;
                        }
                    }
                }
            }
        }
    }

    pub(super) fn active(&self) -> bool {
        self.batches.iter().any(|batch| !batch.finished)
    }

    fn failed(&self) -> bool {
        self.batches
            .iter()
            .any(|batch| batch.summary.failed + batch.summary.review > 0)
    }

    fn progress(&self) -> f32 {
        let mut sum = 0.;
        let mut count = 0;
        for item in self
            .batches
            .iter()
            .filter(|batch| !batch.finished)
            .flat_map(|batch| &batch.items)
        {
            let status = item.status();
            sum += item.fraction(&status);
            count += 1;
        }
        if count == 0 { 1. } else { sum / count as f32 }
    }

    fn rows(&self, range: Range<usize>, browser: &gpui::WeakEntity<FileBrowser>) -> Vec<gpui::Div> {
        self.batches
            .iter()
            .flat_map(|batch| batch.items.iter())
            .skip(range.start)
            .take(range.len())
            .map(|item| {
                let status = item.status();
                let failure = match &*status {
                    Status::Failed(reason) | Status::NeedsReview(reason) => Some(reason),
                    _ => None,
                };
                let progress = matches!(*status, Status::Transferring { .. } | Status::Finalizing);
                div()
                    .w_full()
                    .h(dp(ROW_HEIGHT))
                    .flex()
                    .flex_col()
                    .justify_center()
                    .gap(dp(4.))
                    .px(dp(INSET))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(dp(8.))
                            .line_height(dp(18.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(rgb(0xeeeeee))
                                    .child(item.name().into_owned()),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .max_w(gpui::relative(0.66))
                                    .truncate()
                                    .text_size(dp(text_size::DETAIL))
                                    .text_color(rgb(if failure.is_some() {
                                        0xff9d96
                                    } else {
                                        0xaaaaaa
                                    }))
                                    .child(item.label(&status)),
                            )
                            .when(status.can_cancel(), |row| {
                                let item = item.clone();
                                row.child(
                                    crate::ui::close_button((
                                        "cancel-transfer",
                                        Arc::as_ptr(&item) as usize,
                                    ))
                                    .on_click(
                                        move |_, window, cx| {
                                            cx.stop_propagation();
                                            item.cancel();
                                            window.refresh();
                                        },
                                    ),
                                )
                            }),
                    )
                    .when_some(failure, |row, reason| {
                        let browser = browser.clone();
                        let expanded = self
                            .expanded
                            .as_ref()
                            .is_some_and(|active| Arc::ptr_eq(active, item));
                        let item = item.clone();
                        row.child(
                            div()
                                .id(("failure", Arc::as_ptr(&item) as usize))
                                .flex()
                                .items_center()
                                .gap(dp(8.))
                                .cursor_pointer()
                                .text_size(dp(text_size::DETAIL))
                                .line_height(dp(14.))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_color(rgb(0xaaaaaa))
                                        .child(reason.clone()),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .text_color(rgb(0x61acff))
                                        .child(if expanded { "Hide Details" } else { "Details" }),
                                )
                                .on_click(move |_, _, cx| {
                                    let _ = browser.update(cx, |this, cx| {
                                        this.transfers.expanded = (!expanded).then(|| item.clone());
                                        cx.notify();
                                    });
                                }),
                        )
                    })
                    .when(progress, |row| {
                        row.child(
                            div()
                                .w_full()
                                .h(dp(5.))
                                .rounded_full()
                                .bg(rgb(0x434343))
                                .child(
                                    div()
                                        .h_full()
                                        .rounded_full()
                                        .bg(rgb(0x0a84ff))
                                        .w(gpui::relative(item.fraction(&status))),
                                ),
                        )
                    })
            })
            .collect()
    }

    fn summary(&self) -> Summary {
        let mut summary = Summary::default();
        for batch in self.batches.iter().filter(|batch| batch.finished) {
            summary.copied += batch.summary.copied;
            summary.moved += batch.summary.moved;
            summary.skipped += batch.summary.skipped;
            summary.cancelled += batch.summary.cancelled;
            summary.failed += batch.summary.failed;
            summary.review += batch.summary.review;
        }
        summary
    }

    pub fn button(&self, cx: &mut Context<FileBrowser>) -> impl IntoElement {
        div()
            .id("transfers")
            .when(!self.active(), |button| {
                button.tooltip(crate::ui::tooltip(self.summary().label()))
            })
            .size(dp(BUTTON_WIDTH))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .rounded(dp(radius::MD))
            .when(self.open, |button| button.bg(rgb(0x353535)))
            .hover(|button| button.bg(rgb(0x353535)))
            .cursor_pointer()
            .on_click(cx.listener(|this, _, _, cx| {
                this.transfers.open = true;
                cx.notify();
            }))
            .map(|button| {
                if self.failed() && !self.active() {
                    button.child(native_icons::symbol("exclamationmark.circle", 16.))
                } else if self.active() {
                    button.child(ring(self.progress()))
                } else {
                    button.child(native_icons::symbol("checkmark.circle", 16.))
                }
            })
    }

    pub fn popover(
        &self,
        window: &Window,
        top: Pixels,
        search_amount: f32,
        cx: &mut Context<FileBrowser>,
    ) -> impl IntoElement {
        let rem = window.rem_size();
        let margin = dp(TAB_ROW_END).to_pixels(rem);
        let viewport = window.viewport_size();
        let width = dp(330.)
            .to_pixels(rem)
            .min((viewport.width - margin * 2.).max(px(0.)));
        let search_width = SEARCH_CLOSED + (SEARCH_OPEN - SEARCH_CLOSED) * search_amount;
        let anchor = dp(TAB_ROW_END + search_width + 4.).to_pixels(rem);
        let inset = anchor.min((viewport.width - width - margin).max(margin));
        let count = self
            .batches
            .iter()
            .map(|batch| batch.items.len())
            .sum::<usize>();
        let summary = self.summary();
        let retry = summary.failed > 0;
        let summary = summary.label();
        let details = self.expanded.as_ref().and_then(|item| {
            let status = item.status();
            match &*status {
                Status::Failed(reason) | Status::NeedsReview(reason) => Some(format!(
                    "{} → {}\n{reason}",
                    item.source.display(),
                    item.folder.display()
                )),
                _ => None,
            }
        });
        let reserved = HEADER_HEIGHT
            + 2.
            + if summary.is_empty() { 0. } else { 42. }
            + if details.is_some() { 116. } else { 0. };
        let list_height = dp(ROW_HEIGHT * count as f32)
            .to_pixels(rem)
            .min(dp(320.).to_pixels(rem))
            .min((viewport.height - top - margin - dp(reserved).to_pixels(rem)).max(px(0.)));
        let browser = cx.entity().downgrade();
        let list = uniform_list("transfer-rows", count, move |range, _, cx| {
            browser
                .read_with(cx, |this, _| this.transfers.rows(range, &browser))
                .unwrap_or_default()
        })
        .h(list_height)
        .w_full();
        div()
            .id("transfer-overlay")
            .absolute()
            .inset_0()
            .occlude()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.transfers.close();
                    cx.notify();
                }),
            )
            .child(
                div()
                    .id("transfer-popover")
                    .absolute()
                    .top(top)
                    .right(inset)
                    .w(width)
                    .flex()
                    .flex_col()
                    .rounded(dp(radius::LG))
                    .border_1()
                    .border_color(rgb(0x444444))
                    .bg(rgb(0x282828))
                    .shadow_lg()
                    .overflow_hidden()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .flex()
                            .h(dp(HEADER_HEIGHT))
                            .flex_shrink_0()
                            .items_center()
                            .justify_between()
                            .px(dp(INSET))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child("Transfers"),
                            )
                            .when(retry, |header| {
                                header.child(
                                    div()
                                        .id("retry-transfers")
                                        .px(dp(6.))
                                        .py(dp(3.))
                                        .rounded(dp(radius::XS))
                                        .text_size(dp(text_size::DETAIL))
                                        .text_color(rgb(0x61acff))
                                        .cursor_pointer()
                                        .hover(|b| b.bg(rgb(0x383838)))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.retry_failed(window, cx)
                                        }))
                                        .child("Retry Failed"),
                                )
                            })
                            .when(self.has_finished(), |header| {
                                const DISMISS_PADDING: f32 = 6.;
                                header.child(
                                    div()
                                        .id("dismiss-transfers")
                                        .flex_shrink_0()
                                        .px(dp(DISMISS_PADDING))
                                        .mr(dp(-DISMISS_PADDING))
                                        .py(dp(3.))
                                        .rounded(dp(radius::XS))
                                        .text_size(dp(text_size::DETAIL))
                                        .text_color(rgb(0xcccccc))
                                        .cursor_pointer()
                                        .hover(|button| button.bg(rgb(0x383838)))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.transfers.dismiss_finished();
                                            cx.notify();
                                        }))
                                        .child("Dismiss"),
                                )
                            }),
                    )
                    .when(!summary.is_empty(), |panel| {
                        panel.child(
                            div()
                                .px(dp(INSET))
                                .pb(dp(6.))
                                .text_size(dp(text_size::DETAIL))
                                .text_color(rgb(0xcccccc))
                                .child(summary),
                        )
                    })
                    .child(list)
                    .when_some(details, |panel, detail| {
                        panel.child(
                            div()
                                .id("transfer-detail")
                                .max_h(dp(116.))
                                .overflow_y_scroll()
                                .border_t_1()
                                .border_color(rgb(0x444444))
                                .px(dp(INSET))
                                .py(dp(8.))
                                .text_size(dp(text_size::DETAIL))
                                .line_height(dp(16.))
                                .text_color(rgb(0xeeeeee))
                                .child(detail),
                        )
                    }),
            )
    }
}

#[cfg(any(debug_assertions, feature = "dev-tools"))]
fn advance_simulation(item: &Item, copy: bool, total: u64, elapsed: Option<Duration>) -> bool {
    if item.is_cancelled() {
        item.finish(Status::Cancelled);
        return true;
    }
    let Some(elapsed) = elapsed else {
        return false;
    };
    if elapsed >= SIMULATION_DURATION {
        item.set_bytes(total);
        item.finish(Status::Done { copy });
        return true;
    }
    if !item.advance(Status::Transferring {
        copy,
        total: Some(total),
    }) {
        item.finish(Status::Cancelled);
        return true;
    }
    let progress = elapsed.as_secs_f64() / SIMULATION_DURATION.as_secs_f64();
    item.set_bytes((total as f64 * progress) as u64);
    false
}

fn ring(fraction: f32) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let center = bounds.center();
            let stroke = dp(1.75).to_pixels(window.rem_size());
            let radius = (bounds.size.width.min(bounds.size.height) - stroke) / 2.;
            let radii = point(radius, radius);
            let top = point(center.x, center.y - radius);
            let bottom = point(center.x, center.y + radius);
            let color = rgb(0x0a84ff);

            let mut track = PathBuilder::stroke(stroke);
            track.move_to(top);
            track.arc_to(radii, px(0.), false, true, bottom);
            track.arc_to(radii, px(0.), false, true, top);
            track.close();
            if let Ok(track) = track.build() {
                window.paint_path(track, if fraction >= 1. { color } else { rgb(0x555555) });
            }

            if fraction > 0. && fraction < 1. {
                let angle = fraction * std::f32::consts::TAU;
                let end = point(
                    center.x + radius * angle.sin(),
                    center.y - radius * angle.cos(),
                );
                let mut progress = PathBuilder::stroke(stroke);
                progress.move_to(top);
                progress.arc_to(radii, px(0.), fraction > 0.5, true, end);
                if let Ok(progress) = progress.build() {
                    window.paint_path(progress, color);
                }
            }
        },
    )
    .size(dp(18.))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disconnect_cancels_incoming_and_outgoing_transfers_for_only_that_volume() {
        let volume = std::path::Path::new("/Volumes/Disk");
        let incoming = Arc::new(Item::new(
            "/local/file".into(),
            volume.into(),
            Transfer::Copy,
        ));
        let outgoing = Arc::new(Item::new(
            volume.join("file"),
            "/local".into(),
            Transfer::Copy,
        ));
        let other = Arc::new(Item::new(
            "/Volumes/Disk 2/file".into(),
            "/local".into(),
            Transfer::Copy,
        ));
        let mut transfers = Transfers::default();
        let batch = transfers.start(vec![incoming.clone(), outgoing.clone(), other.clone()]);
        assert!(transfers.uses_volume(volume));
        transfers.disconnected(volume);
        assert!(incoming.is_cancelled() && outgoing.is_cancelled());
        assert!(!other.is_cancelled());
        transfers.finish(batch);
        assert!(!transfers.uses_volume(volume));
    }

    #[test]
    fn retry_omits_published_copies_and_jobs_on_disconnected_disks() {
        let mut transfers = Transfers::default();
        let failed = Arc::new(Item::new(
            "/Volumes/Disk/a".into(),
            "/local".into(),
            Transfer::Move,
        ));
        let published = Arc::new(Item::new(
            "/other/b".into(),
            "/local".into(),
            Transfer::Move,
        ));
        let batch = transfers.start(vec![failed.clone(), published.clone()]);
        failed.finish(Status::Failed("Read failed".into()));
        published.finish(Status::NeedsReview("Source changed".into()));
        transfers.finish(batch);
        transfers.disconnected(std::path::Path::new("/Volumes/Disk"));
        assert!(transfers.take_failed().is_empty());
        assert!(transfers.visible());
        transfers.dismiss_finished();
        assert!(!transfers.visible());
    }

    #[test]
    fn progress_includes_queued_items_and_failed_copies_remain_retryable_after_expiry() {
        let first = Arc::new(Item::new("Projects".into(), "Drive".into(), Transfer::Copy));
        let second = Arc::new(Item::new("Photos".into(), "Drive".into(), Transfer::Copy));
        let mut transfers = Transfers::default();
        let batch = transfers.start(vec![first.clone(), second.clone()]);

        first.advance(Status::Transferring {
            copy: true,
            total: Some(200),
        });
        first.set_bytes(50);
        assert_eq!(transfers.progress(), 0.125);

        first.finish(Status::Done { copy: true });
        assert_eq!(transfers.progress(), 0.5);
        second.finish(Status::Failed("Disk is full".into()));
        transfers.finish(batch);
        transfers.expire(batch);
        assert!(transfers.visible());
        assert_eq!(transfers.summary().label(), "1 copied · 1 failed");
        let retry = transfers.take_failed();
        assert_eq!(retry.len(), 1);
        assert_eq!(retry[0].source, second.source);
        assert_eq!(retry[0].mode, Transfer::Copy);
        assert!(matches!(*retry[0].status(), Status::Queued));
        assert!(transfers.take_failed().is_empty());
    }

    #[test]
    fn finalizing_and_cancellation_are_mutually_exclusive() {
        let first = Item::new("Photos".into(), PathBuf::new(), Transfer::Copy);
        first.advance(Status::Preparing { copy: false });
        first.cancel();
        assert!(!first.advance(Status::Finalizing));
        assert!(!first.finish(Status::Skipped));
        assert!(matches!(*first.status(), Status::Cancelled));

        let second = Item::new("Footage".into(), PathBuf::new(), Transfer::Copy);
        assert!(second.advance(Status::Finalizing));
        second.cancel();
        assert!(second.finish(Status::Done { copy: true }));
        assert!(matches!(*second.status(), Status::Done { .. }));
    }
}
