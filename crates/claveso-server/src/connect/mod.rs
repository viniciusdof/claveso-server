mod jam;
mod machine;
mod service;
mod socket;

pub use jam::JamError;
pub use machine::CommandError;
pub use service::{
    Access, ConnectService, INVITATION_TTL, Joining, Listening, StartedTrack, UserRef,
};
pub use socket::serve;

pub(crate) const MAX_COMMANDS_PER_SECOND: u32 = 60;
pub(crate) const MAX_SOCKETS_PER_DEVICE: usize = 4;
pub(crate) const MAX_SOCKETS_PER_USER: usize = 16;
