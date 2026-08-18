//! Session logic shared by host and client. Everything here is pure: state
//! machines and trackers take events and time, and return decisions. Drivers
//! in `hostcore` / `clientcore` do the I/O.

pub mod state;
pub mod negotiate;
pub mod frames;
pub mod echo;
pub mod adapt;
pub mod reassembly;
pub mod geometry;
pub mod clock;

pub use state::{Action, Event, SessionState, StateMachine};
pub use negotiate::negotiate;
pub use frames::{FrameTracker, FrameStage};
pub use echo::{EchoStamper, InteractionLatency};
pub use adapt::{AdaptInput, AdaptOutput, AdaptiveController};
pub use reassembly::{Reassembler, ReassembledFrame};
pub use geometry::{fit, ScaleMode, Viewport, Rect};
pub use clock::MonoClock;
