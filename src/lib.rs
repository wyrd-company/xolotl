//! Xolotl: an LLM subscription proxy and AI gateway backed by OpenBao.

pub mod accounts;
pub mod catalog;
pub mod cli;
pub mod config;
pub mod context;
pub mod db;
pub mod decode;
pub mod export;
mod forward_proxy;
pub mod gateway;
pub mod holds;
pub mod keys;
pub mod limits;
pub mod mcp;
pub mod metadata;
mod net;
pub mod policy;
pub mod proxy;
pub mod scores;
pub mod secrets;
pub mod server;
pub mod subscription;
pub mod telemetry;
mod timestamps;
pub mod trust;
pub mod vault;
