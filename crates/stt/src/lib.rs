//! Speech to text, built into Smooth. The engine is a Rust port of the stt CLI/tray core:
//! FFmpeg DirectShow capture, LiteLLM uploads, the shared SQLite history and the timing model.
pub mod client;
pub mod engine;
pub mod model;
pub mod recorder;
pub mod store;

pub use engine::{level_from_peak, Cmd, Engine, Event, Phase, Status};
pub use model::{fit_points, Fit};
pub use store::Entry;
