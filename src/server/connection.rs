//! 单条 TCP 连接流式解析, 批量写回与 `PubSubHub` 异步推送桥接.

use std::sync::Arc;
use std::time::Duration;

use bytes::BytesMut;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, mpsc, watch};

use crate::common::Result;
use crate::protocol::{ParseLimits, ProtocolVersion, RespParser, RespValue, encode};
use crate::pubsub::{DeliverStatus, PubSubMessage, PubSubSink};
use crate::server::admin::ConnMeta;
use crate::server::dispatcher::{DispatchOutcome, Dispatcher};

struct TcpPubSubSink {
    tx: mpsc::Sender<PubSubMessage>,
}

impl PubSubSink for TcpPubSubSink {
    fn try_send(&self, msg: PubSubMessage) -> DeliverStatus {
        match self.tx.try_send(msg) {
            Ok(()) => DeliverStatus::Delivered,
            Err(mpsc::error::TrySendError::Full(_)) => DeliverStatus::Full,
            Err(mpsc::error::TrySendError::Closed(_)) => DeliverStatus::Closed,
        }
    }
}

pub(crate) async fn serve_connection(
    mut stream: TcpStream,
    conn_id: u64,
    dispatcher: Arc<Dispatcher>,
    mut shutdown_rx: watch::Receiver<bool>,
    _permit: OwnedSemaphorePermit,
) {
    let srv_cfg = &dispatcher.ctx().config.server;
    let _ = stream.set_nodelay(srv_cfg.tcp_nodelay);
    let mut parser = RespParser::new(ParseLimits {
        max_bulk_len: srv_cfg.proto_max_bulk_len,
        max_buffer_size: srv_cfg.proto_max_buffer_size,
        max_parse_depth: srv_cfg.proto_max_parse_depth,
    });
    let mut conn = ConnMeta::new(
        conn_id,
        stream
            .peer_addr()
            .ok()
            .map(|a| Arc::<str>::from(a.to_string())),
        srv_cfg.requirepass.is_some(),
    );
    let (sub_tx, mut sub_rx) = mpsc::channel::<PubSubMessage>(1024);
    conn.subscriber_id = Some(
        dispatcher
            .ctx()
            .pubsub
            .register_subscriber(Arc::new(TcpPubSubSink { tx: sub_tx })),
    );

    let mut write_buf = BytesMut::with_capacity(8 * 1024);
    let timeout_dur = select_timeout(srv_cfg.read_timeout_ms, srv_cfg.idle_timeout_ms);

    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => break,
            maybe_msg = sub_rx.recv(), if !conn.subscribed_channels.is_empty() => {
                let Some(msg) = maybe_msg else { break; };
                encode(&pubsub_to_resp(msg), conn.protocol, &mut write_buf);
                if write_flush(&mut stream, &mut write_buf, &dispatcher.ctx().metrics).await.is_err() {
                    break;
                }
            }
            read_res = read_into_parser(&mut stream, &mut parser, timeout_dur, &dispatcher.ctx().metrics) => {
                let Ok(true) = read_res else { break; };
                if !handle_parsed_frames(&mut stream, &mut parser, &dispatcher, &mut conn, &mut write_buf).await {
                    break;
                }
            }
        }
    }

    if let Some(id) = conn.subscriber_id {
        dispatcher.unregister_pubsub(id);
    }
    dispatcher.ctx().metrics.connection_closed();
}

async fn handle_parsed_frames(
    stream: &mut TcpStream,
    parser: &mut RespParser,
    dispatcher: &Dispatcher,
    conn: &mut ConnMeta,
    write_buf: &mut BytesMut,
) -> bool {
    let max_buf = parser.read_buf_parts().1;
    if parser.read_buf_parts().0.len() > max_buf {
        let err = crate::common::Error::Protocol("input buffer exceeds max_buffer_size".into());
        encode(
            &RespValue::Error(err.to_resp_error()),
            conn.protocol,
            write_buf,
        );
        let _ = write_flush(stream, write_buf, &dispatcher.ctx().metrics).await;
        return false;
    }
    match drain_parsed_frames(parser, dispatcher, conn, write_buf).await {
        Ok(true) => write_flush(stream, write_buf, &dispatcher.ctx().metrics)
            .await
            .is_ok(),
        Ok(false) => {
            let _ = write_flush(stream, write_buf, &dispatcher.ctx().metrics).await;
            false
        }
        Err(err) => {
            dispatcher
                .ctx()
                .metrics
                .record_error_resp(&err.to_resp_error());
            encode(
                &RespValue::Error(err.to_resp_error()),
                conn.protocol,
                write_buf,
            );
            let _ = write_flush(stream, write_buf, &dispatcher.ctx().metrics).await;
            false
        }
    }
}

const MAX_PIPELINE_BATCH: usize = 64;

async fn drain_parsed_frames(
    parser: &mut RespParser,
    dispatcher: &Dispatcher,
    conn: &mut ConnMeta,
    write_buf: &mut BytesMut,
) -> Result<bool> {
    while let Some(first_cmd) = parser.parse_command_fast()? {
        let Some(second_cmd) = parser.parse_command_fast()? else {
            if !write_outcome(
                dispatcher.dispatch(conn, first_cmd.0, first_cmd.1).await,
                conn.protocol,
                write_buf,
            ) {
                return Ok(false);
            }
            continue;
        };
        let mut batch = Vec::with_capacity(16);
        batch.push(first_cmd);
        batch.push(second_cmd);
        while batch.len() < MAX_PIPELINE_BATCH {
            let Some(next_cmd) = parser.parse_command_fast()? else {
                break;
            };
            batch.push(next_cmd);
        }
        if !dispatcher.dispatch_pipeline(conn, batch, write_buf).await {
            return Ok(false);
        }
    }
    Ok(true)
}

fn write_outcome(outcome: DispatchOutcome, ver: ProtocolVersion, write_buf: &mut BytesMut) -> bool {
    match outcome {
        DispatchOutcome::Reply(resp) => {
            encode(&resp, ver, write_buf);
            true
        }
        DispatchOutcome::ReplyMany(list) => {
            encode_list(&list, ver, write_buf);
            true
        }
        DispatchOutcome::Close(resp) => {
            encode(&resp, ver, write_buf);
            false
        }
    }
}

fn encode_list(list: &[RespValue], ver: ProtocolVersion, dst: &mut BytesMut) {
    for item in list {
        encode(item, ver, dst);
    }
}

async fn write_flush(
    stream: &mut TcpStream,
    buf: &mut BytesMut,
    metrics: &crate::common::ServerMetrics,
) -> std::io::Result<()> {
    if buf.is_empty() {
        return Ok(());
    }
    let len = buf.len() as u64;
    stream.write_all(buf).await?;
    metrics.record_net_output_bytes(len);
    buf.clear();
    Ok(())
}

async fn read_into_parser(
    stream: &mut TcpStream,
    parser: &mut RespParser,
    timeout: Option<Duration>,
    metrics: &crate::common::ServerMetrics,
) -> std::io::Result<bool> {
    let (buf, max_buf) = parser.read_buf_parts();
    if buf.len() > max_buf {
        return Ok(true);
    }
    if buf.capacity() - buf.len() < 4096 {
        buf.reserve(16 * 1024);
    }
    let n = match timeout {
        Some(dur) => tokio::time::timeout(dur, stream.read_buf(buf))
            .await
            .map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::TimedOut, "connection timeout")
            })??,
        None => stream.read_buf(buf).await?,
    };
    if n > 0 {
        metrics.record_net_input_bytes(n as u64);
    }
    Ok(n > 0)
}

fn select_timeout(read_ms: u64, idle_ms: u64) -> Option<Duration> {
    match (read_ms, idle_ms) {
        (0, 0) => None,
        (r, 0) => Some(Duration::from_millis(r)),
        (0, i) => Some(Duration::from_millis(i)),
        (r, i) => Some(Duration::from_millis(r.min(i))),
    }
}

fn pubsub_to_resp(msg: PubSubMessage) -> RespValue {
    match msg {
        PubSubMessage::Message { channel, payload } => RespValue::Push(vec![
            RespValue::BulkString(Some(bytes::Bytes::from_static(b"message"))),
            RespValue::BulkString(Some(channel)),
            RespValue::BulkString(Some(payload)),
        ]),
        PubSubMessage::PMessage {
            pattern,
            channel,
            payload,
        } => RespValue::Push(vec![
            RespValue::BulkString(Some(bytes::Bytes::from_static(b"pmessage"))),
            RespValue::BulkString(Some(pattern)),
            RespValue::BulkString(Some(channel)),
            RespValue::BulkString(Some(payload)),
        ]),
    }
}
