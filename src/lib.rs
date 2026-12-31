//! Single fights: aim mistakes, unchecked angles, better choices, being caught by surprise.

pub mod aim_errors;
pub mod ambush;
pub mod angles;
pub mod choices;
pub mod clearing;
pub mod known;

// The shared base, the only library this one uses.
use perch::*;
