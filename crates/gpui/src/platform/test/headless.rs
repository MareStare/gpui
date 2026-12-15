//! The run loop of a test platform that runs an app in real time, with no OS window.

#[cfg(any(test, feature = "headless"))]
use crate::{BackgroundExecutor, ForegroundExecutor, PlatformHeadlessRenderer, PlatformTextSystem};
use crate::{Platform, TestPlatform, TestWindow};
#[cfg(any(test, feature = "headless"))]
use anyhow::Result;
#[cfg(any(test, feature = "headless"))]
use std::{rc::Rc, sync::Arc};
use std::{
    rc::Weak,
    time::{Duration, Instant},
};

/// The time between the frames of the run loop.
const FRAME_INTERVAL: Duration = Duration::from_millis(16);

/// A platform with no OS windows, for an app that runs in real time.
///
/// Background work runs on a pool of threads, and timers fire in real time. The windows
/// draw with `renderer_factory`. Text uses `text_system`, so it can have the metrics of
/// the OS. [`crate::Application::run`] blocks on this platform until the app quits.
#[cfg(any(test, feature = "headless"))]
pub fn headless_platform(
    renderer_factory: Box<dyn Fn() -> Result<Option<Box<dyn PlatformHeadlessRenderer>>>>,
    text_system: Arc<dyn PlatformTextSystem>,
    scale_factor: f32,
) -> Rc<dyn Platform> {
    let dispatcher = Arc::new(crate::ThreadedDispatcher::new());
    let platform = TestPlatform::with_platform(
        BackgroundExecutor::new(dispatcher.clone()),
        ForegroundExecutor::new(dispatcher),
        text_system,
        Some(renderer_factory),
    );
    platform.window_scale_factor.set(scale_factor);
    platform
}

impl TestPlatform {
    /// Runs the main tasks and delivers the frames in real time until the app quits. Only a
    /// platform with a threaded dispatcher runs, such as the one of `headless_platform`.
    pub(super) fn run_in_real_time(&self, on_finish_launching: Box<dyn FnOnce()>) {
        let dispatcher = self.foreground_executor().dispatcher().clone();
        let dispatcher = dispatcher
            .as_threaded()
            .expect("the run loop needs a threaded dispatcher");
        *self.windows.borrow_mut() = Some(Vec::new());
        on_finish_launching();
        let mut next_frames = Instant::now();
        while !self.quitting.get() {
            dispatcher.run_ready_main_tasks();
            let now = Instant::now();
            if now >= next_frames {
                self.deliver_frames();
                // A loop that missed a whole frame starts the cadence again, so that it
                // delivers no burst of late frames.
                next_frames += FRAME_INTERVAL;
                if next_frames <= now {
                    next_frames = now + FRAME_INTERVAL;
                }
            }
            dispatcher.wait_for_main_work(next_frames.saturating_duration_since(Instant::now()));
        }
        *self.windows.borrow_mut() = None;
        if let Some(mut callback) = self.quit_callback.borrow_mut().take() {
            callback();
        }
        // The app can outlive the run, as can a timer that holds the dispatcher.
        dispatcher.shutdown();
    }

    /// Draws each window that has a scheduled frame.
    fn deliver_frames(&self) {
        let windows = {
            let mut windows = self.windows.borrow_mut();
            let windows = windows.as_mut().expect("the platform runs");
            windows.retain(|window| window.strong_count() > 0);
            windows.iter().filter_map(Weak::upgrade).collect::<Vec<_>>()
        };
        for window in windows {
            TestWindow(window).simulate_scheduled_frame();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::headless_platform;
    use crate::{
        AppContext as _, Application, Bounds, Context, InteractiveElement as _, IntoElement,
        NoopTextSystem, ParentElement as _, Pixels, Render, StatefulInteractiveElement as _,
        Styled as _, Window, WindowOptions, div, point, px, size,
    };
    use std::{cell::Cell, rc::Rc, sync::Arc, time::Duration};

    fn named_child(name: &'static str, left: f32, width: f32) -> impl IntoElement {
        div()
            .absolute()
            .left(px(left))
            .size(px(width))
            .debug_selector(|| name.to_owned())
    }

    struct NamedBox;

    impl Render for NamedBox {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .child(
                    div()
                        .absolute()
                        .left(px(10.))
                        .top(px(20.))
                        .size(px(30.))
                        .debug_selector(|| "box".to_owned())
                        .child(div().id("press-me").size(px(6.)).on_click(|_, _, _| {})),
                )
                .child(
                    div()
                        .absolute()
                        .left(px(60.))
                        .top(px(60.))
                        .size(px(30.))
                        .overflow_hidden()
                        .child(named_child("cut", 24., 12.))
                        .child(named_child("hidden", 36., 6.)),
                )
        }
    }

    #[test]
    fn test_headless_app_draws_a_frame_and_runs_its_quit_callbacks() {
        let quit = Rc::new(Cell::new(false));
        let scale = Rc::new(Cell::new(0.));
        let names = Rc::new(Cell::new(Vec::<(String, Bounds<Pixels>)>::new()));
        let platform = headless_platform(Box::new(|| Ok(None)), Arc::new(NoopTextSystem), 1.5);
        let end_of_threads = platform
            .foreground_executor()
            .dispatcher()
            .as_threaded()
            .unwrap()
            .end_of_threads();
        let (on_quit, seen_scale, seen_names) = (quit.clone(), scale.clone(), names.clone());
        let app = Application::with_platform(platform);
        app.on_open_urls(|_| {});
        app.run(move |cx| {
            cx.background_executor()
                .timer(Duration::from_secs(3600))
                .detach();
            cx.on_app_quit(move |_| {
                on_quit.set(true);
                async {}
            })
            .detach();
            let open = cx.open_window(WindowOptions::default(), move |window, cx| {
                seen_scale.set(window.scale_factor());
                window.on_next_frame(move |window, cx| {
                    let names = window.named_elements();
                    seen_names.set(
                        names
                            .map(|element| (element.name().to_owned(), element.visible_bounds()))
                            .collect(),
                    );
                    cx.quit();
                });
                cx.new(|_| NamedBox)
            });
            cx.spawn(async move |_| open.await.unwrap()).detach();
        });
        assert!(quit.get());
        assert_eq!(scale.get(), 1.5);
        let names = names.take();
        let named_box = Bounds::new(point(px(10.), px(20.)), size(px(30.), px(30.)));
        let press = Bounds::new(point(px(10.), px(20.)), size(px(6.), px(6.)));
        let cut = Bounds::new(point(px(84.), px(60.)), size(px(6.), px(12.)));
        assert_eq!(
            names,
            [
                ("box".to_owned(), named_box),
                ("press-me".to_owned(), press),
                ("cut".to_owned(), cut),
            ]
        );
        end_of_threads();
    }
}
