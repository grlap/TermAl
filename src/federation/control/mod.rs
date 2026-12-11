// Timing and heartbeat of the federation control channel.
//
// One child per responsibility, as each file's own header states it:
// - clock: monotonic control deadlines and an explicit fixture clock;
// - settings: immutable control timing and test phase notifications per
//   channel;
// - heartbeat: symmetric authenticated heartbeat deadlines and freshness
//   sequencing.
//
// The three are private. This module re-exports by name what production
// code in the rest of termal takes from them and, under cfg(test),
// heartbeat and settings whole.
//
// Does not own: global Tokio time or persistence.
//
// The children were files in src/, named federation_control_*.rs.

mod clock;
mod heartbeat;
mod settings;

pub(crate) use self::clock::FederationControlClock;
pub(crate) use self::heartbeat::{federation_control_central, federation_control_satellite};
pub(crate) use self::settings::FederationControlSettings;

#[cfg(test)]
pub(crate) use self::{heartbeat::*, settings::*};
