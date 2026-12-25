#![forbid(unsafe_code)]

mod fill_watch;
mod order_response;
mod reduce_ioc;

pub use fill_watch::{
    CHECKED_FILL_CAPACITY, ExchangeTime, Fill, FillWatch, FillWatchError, Recorded, parse_fills,
};
pub use glitch_risk::account::Side;
pub use order_response::{OrderOutcome, OrderResponseError, TimeInForce, parse_order_response};

pub use reduce_ioc::{
    BtcPerpMeta, ReduceIoc, ReduceIocError, reconcile_reduce_ioc, submit_reduce_ioc,
};

pub mod baseline;
pub mod btc_replay;
pub mod btc_signal;
pub mod websocket;
