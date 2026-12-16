pub mod communication;
pub mod macos_gl;
pub mod player;
pub mod subtitle_worker;
pub mod thumbnailer;
pub mod video_ready;

pub use communication::{
    CmdVal, InMsg, InMsgArgs, InMsgFn, PlayerEnded, PlayerEvent, PlayerProprChange, PlayerResponse,
    PropKey, PropVal,
};
pub use player::{get_chapters, get_playback_stats, set_glsl_shaders, Player};

#[cfg(test)]
mod communication_tests;
