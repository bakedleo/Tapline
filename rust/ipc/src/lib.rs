//! JSON-RPC 2.0 over the named pipe `\\.\pipe\<product>`: one message per line. The service answers
//! requests and sends notifications to the clients which have subscribed to them.

pub mod client;
pub mod edition;
pub mod pipe;
pub mod security;
pub mod server;
pub mod video;

pub use client::RpcClient;
pub use server::RpcServer;

/// The pipe of the service.
pub const PIPE_NAME: &str = edition::PRODUCT;

pub const PARSE_ERROR: i32 = -32700;
pub const METHOD_NOT_FOUND: i32 = -32601;
pub const INVALID_PARAMS: i32 = -32602;
pub const FAILED: i32 = -32000;

/// The answer to a request which can't be fulfilled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RpcError {
    pub code: i32,
    pub message: String,
}

impl RpcError {
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(INVALID_PARAMS, message)
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RpcError {}

impl From<std::io::Error> for RpcError {
    fn from(e: std::io::Error) -> Self {
        Self::new(FAILED, e.to_string())
    }
}
