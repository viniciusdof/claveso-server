mod machine;
mod service;
mod socket;

pub use machine::{CommandError, Context, MAX_QUEUE_LEN, apply, command_name, device_left};
pub use service::ConnectService;
pub use socket::serve;
