//! The part of SkyMux that runs on your device. Start it with [`Engine::start`].

pub mod app_stream;
pub mod app_traffic;
pub mod config;
pub mod control;
mod device_watch;
pub mod direct;
pub mod direct_sites;
pub mod doctor;
pub mod engine;
mod hotspot;
mod learning;
pub mod mode;
mod names;
mod nearer;
pub mod pac;
mod pack_list;
mod packages;
mod packing;
mod page_times;
mod ping;
mod proxy;
mod race;
pub mod radio_info;
pub mod recorder;
pub mod saved;
mod trouble;

pub use app_stream::AppStream;
pub use app_traffic::{AppTraffic, Call};
pub use config::{
    ClientListenConfig, DEFAULT_CONTROL_HEADER_TIMEOUT, DEFAULT_CONTROL_MAX_CONCURRENT_CONNS,
    DEFAULT_CONTROL_RATE_LIMIT_MAX_REQUESTS, DEFAULT_CONTROL_RATE_LIMIT_WINDOW,
};
pub use direct_sites::{site_of, DirectSites};
pub use engine::Engine;
pub use learning::{forget_checkups, share_checkup, LearningConfig, Pace};
pub use mode::{Diagnostics, Mode, Proxies, Status};
pub use pack_list::{
    pack_status, remove_page, ArrivedPage, LaterPage, PackChange, PackChoices, PackStatus,
};
pub use packages::{Installed, PipRequest, Prepared, Registries, RUN_HEADER};
pub use packing::{change_pack_list, pack_once, wants_packing, PackReport};
pub use page_times::PageTimes;
pub use proxy::express::{is_page_saved, SaveError};
pub use saved::{PageCopy, PageKind, SavedPage, SavedPages};
pub use skymux_core::CallFlow;
pub use skymux_proto::calls::is_call_server_port;
pub use trouble::Trouble;
