//! The pipelines a window's first frames draw with, made on threads of their
//! own while the host builds its first window (`GpuContext::prepare_in_background`),
//! instead of on the main thread as those frames first meet them.
//!
//! A launch's first frames draw through wgpu while their textures upload
//! (its quads, and a backdrop blur's passes where the interface has one),
//! then, on macOS, encode with Metal directly (`metal_frame`), whose own
//! quads and blur are other pipelines again. Each pipeline is a trip to
//! Metal's compiler service: on an M5 Max launching Zeron, the main thread
//! spent 0.3 to 0.9 s making them, between the window and the first frame
//! that took a key. Made here, in parallel with the host's own work (and
//! with each other: the compiler service runs several at once), they are
//! taken ready. A wgpu frame can run while the optional direct Metal
//! pipelines are still compiling. A pipeline required for wgpu rendering
//! is waited for if it is not done yet.
//!
//! Only a context prepared in the background (a host's launch) on macOS
//! warms: a context made in place (tests, offscreen renderers, the
//! instruction gate's scenes) and other platforms make their pipelines as
//! their frames meet them, as they always have.

use std::cell::RefCell;
#[cfg(any(target_os = "macos", test))]
use std::task::Poll;
use std::thread::JoinHandle;

/// A thing being made on a thread of its own, taken once by whoever needs it.
pub(crate) struct Warming<T>(RefCell<Option<(&'static str, JoinHandle<T>)>>);

impl<T: Send + 'static> Warming<T> {
    /// `make` started on a thread named for `name`; nothing if no thread
    /// could be had (it is then made as it is met, as without warming).
    /// With `ZGX_PROFILE`, a mark as it is made (`profile::mark`).
    pub(crate) fn start(name: &'static str, make: impl FnOnce() -> T + Send + 'static) -> Self {
        let made = move || {
            let started = crate::present_log::enabled().then(std::time::Instant::now);
            crate::present_log::log(|| format!("gpu warm-start name={name}"));
            let made = make();
            if let Some(started) = started {
                crate::present_log::log(|| {
                    format!(
                        "gpu warm-ready name={name} elapsed_us={}",
                        started.elapsed().as_micros()
                    )
                });
            }
            zgx::profile::mark(&format!("warm {name} made"));
            made
        };
        Self(RefCell::new(
            std::thread::Builder::new()
                .name(format!("zgx warm {name}"))
                .spawn(made)
                .ok()
                .map(|handle| (name, handle)),
        ))
    }

    /// What was made, waited for if it is still being made; `None` if it was
    /// taken already, never started, or its thread panicked. With
    /// `ZGX_PROFILE`, a frame that waits says so.
    pub(crate) fn take(&self) -> Option<T> {
        let (name, handle) = self.0.borrow_mut().take()?;
        let ready_before_join = handle.is_finished();
        let started = crate::present_log::enabled().then(std::time::Instant::now);
        if !ready_before_join {
            zgx::profile::mark(&format!("waiting for warm {name}"));
        }
        let value = handle.join().ok();
        if let Some(started) = started {
            crate::present_log::log(|| {
                format!(
                    "gpu warm-join name={name} ready_before={ready_before_join} elapsed_us={}",
                    started.elapsed().as_micros()
                )
            });
        }
        value
    }

    /// Leave an unfinished worker in the slot for the next eligible frame.
    #[cfg(any(target_os = "macos", test))]
    pub(crate) fn try_take(&self) -> Poll<Option<T>> {
        if self
            .0
            .borrow()
            .as_ref()
            .is_some_and(|(_, handle)| !handle.is_finished())
        {
            return Poll::Pending;
        }
        Poll::Ready(self.take())
    }
}

impl<T> Default for Warming<T> {
    fn default() -> Self {
        Self(RefCell::new(None))
    }
}

/// The quad pipelines every wgpu frame draws with (`QuadPipelines`), for
/// the target's format: over and replacing, full and basic.
pub(crate) struct Quads {
    pub(crate) shader: wgpu::ShaderModule,
    pub(crate) full: wgpu::RenderPipeline,
    pub(crate) full_clear: wgpu::RenderPipeline,
    pub(crate) basic: wgpu::RenderPipeline,
    pub(crate) basic_clear: wgpu::RenderPipeline,
}

impl Quads {
    pub(crate) fn make(device: &wgpu::Device, layout: &wgpu::PipelineLayout) -> Self {
        let shader = crate::quad_shader(device);
        let pipeline =
            |blend, basic| crate::quad_pipeline(device, &shader, layout, blend, None, basic);
        Self {
            full: pipeline(Some(crate::OVER), false),
            full_clear: pipeline(None, false),
            basic: pipeline(Some(crate::OVER), true),
            basic_clear: pipeline(None, true),
            shader,
        }
    }
}

/// What a launch's context warms: each started as the device is made.
#[derive(Default)]
pub(crate) struct Warm {
    pub(crate) quads: Warming<Quads>,
    pub(crate) blur: Warming<crate::BlurPipelines>,
    #[cfg(target_os = "macos")]
    pub(crate) metal: Warming<Option<crate::metal_frame::Parts>>,
}

impl Warm {
    /// Start making them, each on a thread of its own.
    pub(crate) fn start(device: &wgpu::Device, quad_layout: &wgpu::PipelineLayout) -> Self {
        let (d, layout) = (device.clone(), quad_layout.clone());
        let quads = Warming::start("quads", move || Quads::make(&d, &layout));
        let d = device.clone();
        let blur = Warming::start("blur", move || crate::BlurPipelines::new(&d));
        #[cfg(target_os = "macos")]
        let metal = {
            let d = device.clone();
            Warming::start("metal", move || {
                crate::metal_frame::Parts::make_with_blur(&d).ok()
            })
        };
        Self {
            quads,
            blur,
            #[cfg(target_os = "macos")]
            metal,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_warmup_keeps_the_worker_surviving_an_early_take() {
        let (finish, wait) = std::sync::mpsc::channel();
        let warm = Warming::start("test", move || {
            wait.recv_timeout(std::time::Duration::from_secs(3))
                .expect("the renderer must return while the worker is pending");
            42
        });
        assert_eq!(warm.try_take(), Poll::Pending);
        assert_eq!(warm.try_take(), Poll::Pending);
        finish.send(()).unwrap();
        assert_eq!(warm.take(), Some(42));
        assert_eq!(warm.try_take(), Poll::Ready(None));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_frame_draws_while_the_direct_metal_pipelines_are_pending() {
        use crate::{GpuContext, GpuRenderer, metal_frame::Parts};
        use zgx::scene::{Color, Layout, NodeKind, Rect, Scene, Style};

        let Ok(mut context) = GpuContext::new() else {
            eprintln!("no GPU here");
            return;
        };
        let inner = std::rc::Rc::get_mut(&mut context.inner).unwrap();
        let Ok(parts) = Parts::make(&inner.device) else {
            eprintln!("no Metal device here");
            return;
        };
        let (finish, wait) = std::sync::mpsc::channel();
        inner.warm_metal = Warming::start("test metal", move || {
            wait.recv_timeout(std::time::Duration::from_secs(10))
                .expect("a frame must finish while direct Metal is pending");
            Some(parts)
        });
        let mut gpu = GpuRenderer::new_with_context(32, 32, &context).unwrap();
        let mut scene = Scene::new(32., 32.);
        let root = scene.root();
        scene.set_kind(root, NodeKind::Container(Layout::Overlay));
        scene.append(
            root,
            NodeKind::Rect(Color(255, 0, 0, 255)),
            Style {
                width: Some(32.),
                height: Some(32.),
                ..Default::default()
            },
        );
        scene.flush();
        let damage = [Rect::new(0., 0., 32., 32.)];
        gpu.render(&scene, &damage).unwrap();
        assert!(
            gpu.metal_frame.get().is_none(),
            "direct Metal stayed pending"
        );
        finish.send(()).unwrap();
        let fallback = gpu.readback().unwrap();
        assert_eq!(&fallback[..4], &[255, 0, 0, 255]);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while gpu.ready_metal_frame().is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "worker did not finish"
            );
            std::thread::yield_now();
        }
        gpu.render(&scene, &damage).unwrap();
        assert_eq!(gpu.readback().unwrap(), fallback);
    }
}
