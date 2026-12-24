//! Native Direct3D replacement on Vulkan (step 5.4 of `docs/bootanim.md`, section 4).
//!
//! Batch 1: instance, device, window or headless, `Swap` presenting a 1280x720 image cleared to a
//! colour that follows the frame number, fence bookkeeping, frame dump.

pub mod bind;
pub mod cmdbuf;
pub mod d3d17559;
pub mod d3d2135;
pub mod decode;
mod edram;
mod exec;
pub(crate) mod draw;
mod geom;
mod latch;
mod mirror;
mod texcache;
pub mod layout;
mod passes;
mod pipes;
pub mod native;
mod res;
pub mod tiling;
pub mod shaders;
mod swap;
mod vk;

pub use vk::WindowHandles;
use std::path::PathBuf;
use std::sync::OnceLock;

/// What the launcher asked for.
#[derive(Debug, Default)]
pub struct Config {
    /// No window and no swapchain; `Swap` has no swapchain to pace it.
    pub headless: bool,
    /// Window handles of the launcher's main thread (ignored when headless).
    pub window: Option<WindowHandles>,
    /// Directory receiving `frame-<n>.png` for each swap listed in `dump_at`.
    pub dump_dir: Option<PathBuf>,
    /// Frame numbers (0-based count of `Swap` calls) to dump.
    pub dump_at: Vec<u64>,
    /// Directory with `index.txt`, `S<n>.spv` and `S<n>.meta` (`run` writes `cache/<sha1>/shaders/`).
    pub shader_dir: Option<PathBuf>,
    /// Further shader directories (a second module sharing the process, such as the boot animation next to dash):
    /// the shaders are keyed by guest container address, so the sets do not collide.
    pub more_shader_dirs: Vec<PathBuf>,
}

static CONFIG: OnceLock<Config> = OnceLock::new();

/// Sets the configuration; must be called before the guest creates its device.
pub fn configure(c: Config) {
    let _ = CONFIG.set(c);
}

pub(crate) fn config() -> &'static Config {
    CONFIG.get_or_init(|| Config { headless: true, ..Config::default() })
}
