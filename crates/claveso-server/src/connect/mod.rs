mod machine;
mod service;
mod socket;

pub use machine::{CommandError, Context, apply, command_name, device_left};
pub use service::ConnectService;
pub use socket::serve;
