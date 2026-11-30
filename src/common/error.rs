//! AiKv 统一类型化错误与 RESP 错误映射.

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("I/O 错误: {0}")]
    Io(#[from] std::io::Error),

    #[error("存储错误: {0}")]
    Storage(#[from] aidb::Error),

    #[error("协议错误: {0}")]
    Protocol(String),

    #[error("配置错误: {0}")]
    Config(String),

    #[error("编解码错误: {0}")]
    Codec(String),

    #[error("WRONGTYPE Operation against a key holding the wrong kind of value")]
    WrongType,

    #[error("CROSSSLOT Keys in request don't hash to the same slot")]
    CrossSlot,

    #[error("MOVED {slot} {addr}")]
    Moved { slot: u16, addr: String },

    #[error("ASK {slot} {addr}")]
    Ask { slot: u16, addr: String },

    #[error("TRYAGAIN {0}")]
    TryAgain(String),

    #[error("CLUSTERDOWN {0}")]
    ClusterDown(String),

    #[error("NOSCRIPT {0}")]
    NoScript(String),

    #[error("BUSYKEY Target key name already exists.")]
    BusyKey,

    #[error("NOAUTH Authentication required.")]
    NoAuth,

    #[error("READONLY {0}")]
    ReadOnly(String),

    #[error("ERR wrong number of arguments for '{0}' command")]
    WrongArity(String),

    #[error("ERR unknown command '{0}'")]
    UnknownCommand(String),

    #[error("ERR syntax error: {0}")]
    Syntax(String),

    #[error("ERR value is not an integer or out of range")]
    NotInteger,

    #[error("ERR value is not a valid float")]
    NotFloat,

    #[error("ERR {0}")]
    Command(String),

    #[error("ERR {0}")]
    Script(String),

    #[error("ERR {0}")]
    Cluster(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    /// 返回标准 RESP 错误码前缀.
    pub fn resp_code(&self) -> &'static str {
        match self {
            Self::WrongType => "WRONGTYPE",
            Self::CrossSlot => "CROSSSLOT",
            Self::Moved { .. } => "MOVED",
            Self::Ask { .. } => "ASK",
            Self::TryAgain(_) => "TRYAGAIN",
            Self::ClusterDown(_) => "CLUSTERDOWN",
            Self::NoScript(_) => "NOSCRIPT",
            Self::BusyKey => "BUSYKEY",
            Self::NoAuth => "NOAUTH",
            Self::ReadOnly(_) => "READONLY",
            _ => "ERR",
        }
    }

    /// 构造不带前导 `-` 与尾部 `\r\n` 的清洗后 RESP 错误文本.
    pub fn to_resp_error(&self) -> String {
        let raw = match self {
            Self::Io(e) => format!("ERR I/O error: {e}"),
            Self::Storage(e) => format!("ERR storage error: {e}"),
            Self::Protocol(msg) => format!("ERR protocol error: {msg}"),
            Self::Config(msg) => format!("ERR config error: {msg}"),
            Self::Codec(msg) => format!("ERR codec error: {msg}"),
            Self::WrongType
            | Self::CrossSlot
            | Self::Moved { .. }
            | Self::Ask { .. }
            | Self::TryAgain(_)
            | Self::ClusterDown(_)
            | Self::NoScript(_)
            | Self::BusyKey
            | Self::NoAuth
            | Self::ReadOnly(_)
            | Self::WrongArity(_)
            | Self::UnknownCommand(_)
            | Self::Syntax(_)
            | Self::NotInteger
            | Self::NotFloat
            | Self::Command(_)
            | Self::Script(_)
            | Self::Cluster(_) => self.to_string(),
        };
        sanitize_resp_line(&raw)
    }

    /// 判断是否为集群槽重定向错误 (`MOVED` 或 `ASK`).
    pub fn is_redirect(&self) -> bool {
        matches!(self, Self::Moved { .. } | Self::Ask { .. })
    }
}

fn sanitize_resp_line(input: &str) -> String {
    if !input.contains(['\r', '\n']) {
        return input.to_string();
    }
    input.replace(['\r', '\n'], " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_resp_codes_and_redirects() {
        assert_eq!(Error::WrongType.resp_code(), "WRONGTYPE");
        assert_eq!(Error::CrossSlot.resp_code(), "CROSSSLOT");
        assert_eq!(Error::BusyKey.resp_code(), "BUSYKEY");
        assert_eq!(Error::NoAuth.resp_code(), "NOAUTH");
        assert_eq!(Error::NoScript("missing".into()).resp_code(), "NOSCRIPT");
        assert_eq!(Error::TryAgain("migrating".into()).resp_code(), "TRYAGAIN");
        assert_eq!(Error::ClusterDown("down".into()).resp_code(), "CLUSTERDOWN");
        assert_eq!(Error::ReadOnly("replica".into()).resp_code(), "READONLY");
        assert_eq!(Error::NotInteger.resp_code(), "ERR");
        assert_eq!(Error::NotFloat.resp_code(), "ERR");

        let moved = Error::Moved {
            slot: 42,
            addr: "127.0.0.1:6379".into(),
        };
        let ask = Error::Ask {
            slot: 42,
            addr: "127.0.0.1:6380".into(),
        };
        assert_eq!(moved.resp_code(), "MOVED");
        assert_eq!(ask.resp_code(), "ASK");
        assert!(moved.is_redirect());
        assert!(ask.is_redirect());
        assert!(!Error::CrossSlot.is_redirect());
        assert_eq!(moved.to_resp_error(), "MOVED 42 127.0.0.1:6379");
        assert_eq!(ask.to_resp_error(), "ASK 42 127.0.0.1:6380");
    }

    #[test]
    fn error_sanitizes_crlf_and_converts_sources() {
        let dirty = Error::Command("bad\r\nline\nnext".into());
        let text = dirty.to_resp_error();
        assert!(text.starts_with("ERR "));
        assert!(!text.contains('\r'));
        assert!(!text.contains('\n'));
        assert!(text.contains("bad  line next"));

        let io_err: Error = std::io::Error::other("disk full").into();
        assert!(io_err.to_resp_error().starts_with("ERR "));

        let db_err: Error = aidb::Error::Corruption("bad crc".into()).into();
        assert!(db_err.to_resp_error().starts_with("ERR "));
    }
}
