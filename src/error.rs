//! Error types for the RIP core. Every fallible API returns `Error`;
//! decode paths must stay panic-free on untrusted data.

use thiserror::Error;

#[derive(Error, Debug)]
pub enum Error {
    #[error("input error: {0}")]
    Input(String),
    #[error("decode error: {0}")]
    Decode(String),
    #[error("color management error: {0}")]
    Color(String),
    #[error("render error: {0}")]
    Render(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("config error: {0}")]
    Config(String),
}

pub type Result<T> = std::result::Result<T, Error>;
