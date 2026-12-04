//! `INFO` 命令分段过滤与格式化调度 (`server`, `clients`, `memory`, `persistence`, `stats`, `replication`, `cpu`, `commandstats`, `latencystats`, `errorstats`, `cluster`, `keyspace`, `aidb`).

use std::sync::Arc;

use bytes::Bytes;

use crate::common::{AiKvConfig, ServerMetrics};
use crate::engine::CommandEngine;
use crate::protocol::RespValue;
use crate::pubsub::PubSubHub;
use crate::script::ScriptRuntime;
use crate::server::ServerRuntimeInfo;
use crate::server::backend::ExecutionBackend;

mod aidb_section;
mod sections;
pub(crate) mod sys;

pub(crate) struct InfoCtx<'a> {
    pub(crate) cfg: &'a AiKvConfig,
    pub(crate) backend: &'a ExecutionBackend,
    pub(crate) metrics: &'a Arc<ServerMetrics>,
    pub(crate) runtime: &'a Arc<ServerRuntimeInfo>,
    pub(crate) scripts: &'a Arc<ScriptRuntime>,
    pub(crate) pubsub: &'a Arc<PubSubHub>,
    pub(crate) engine: &'a Arc<CommandEngine>,
}

#[derive(Default)]
struct InfoSections {
    server: bool,
    clients: bool,
    memory: bool,
    persistence: bool,
    stats: bool,
    replication: bool,
    cpu: bool,
    commandstats: bool,
    latencystats: bool,
    errorstats: bool,
    cluster: bool,
    keyspace: bool,
    aidb: bool,
}

impl InfoSections {
    fn default_set() -> Self {
        Self {
            server: true,
            clients: true,
            memory: true,
            persistence: true,
            stats: true,
            replication: true,
            cpu: true,
            commandstats: false,
            latencystats: false,
            errorstats: true,
            cluster: true,
            keyspace: true,
            aidb: true,
        }
    }

    fn all() -> Self {
        Self {
            commandstats: true,
            latencystats: true,
            ..Self::default_set()
        }
    }

    fn from_args(args: &[Bytes]) -> Self {
        if args.is_empty() {
            return Self::default_set();
        }
        let mut out = Self::default();
        for arg in args {
            let token = String::from_utf8_lossy(arg).to_ascii_lowercase();
            match token.as_str() {
                "all" | "everything" => return Self::all(),
                "default" => out.merge(&Self::default_set()),
                "server" => out.server = true,
                "clients" => out.clients = true,
                "memory" => out.memory = true,
                "persistence" => out.persistence = true,
                "stats" => out.stats = true,
                "replication" => out.replication = true,
                "cpu" => out.cpu = true,
                "commandstats" => out.commandstats = true,
                "latencystats" => out.latencystats = true,
                "errorstats" => out.errorstats = true,
                "cluster" => out.cluster = true,
                "keyspace" => out.keyspace = true,
                "aidb" => out.aidb = true,
                _ => {}
            }
        }
        out
    }

    fn merge(&mut self, other: &Self) {
        self.server |= other.server;
        self.clients |= other.clients;
        self.memory |= other.memory;
        self.persistence |= other.persistence;
        self.stats |= other.stats;
        self.replication |= other.replication;
        self.cpu |= other.cpu;
        self.commandstats |= other.commandstats;
        self.latencystats |= other.latencystats;
        self.errorstats |= other.errorstats;
        self.cluster |= other.cluster;
        self.keyspace |= other.keyspace;
        self.aidb |= other.aidb;
    }
}

pub(crate) fn handle_info(ctx: &InfoCtx<'_>, args: &[Bytes]) -> RespValue {
    let sec = InfoSections::from_args(args);
    let snap = ctx.metrics.snapshot();
    let mut out = String::with_capacity(4096);
    let mut first = true;

    let mut append_sec = |enabled: bool, write_fn: &mut dyn FnMut(&mut String)| {
        if !enabled {
            return;
        }
        if !first {
            out.push_str("\r\n");
        }
        first = false;
        write_fn(&mut out);
    };

    append_sec(sec.server, &mut |o| sections::write_server_section(o, ctx));
    append_sec(sec.clients, &mut |o| {
        sections::write_clients_section(o, ctx, &snap);
    });
    append_sec(sec.memory, &mut |o| sections::write_memory_section(o, ctx));
    append_sec(sec.persistence, &mut |o| {
        sections::write_persistence_section(o, ctx);
    });
    append_sec(sec.stats, &mut |o| {
        sections::write_stats_section(o, ctx, &snap);
    });
    append_sec(sec.replication, &mut sections::write_replication_section);
    append_sec(sec.cpu, &mut sections::write_cpu_section);
    append_sec(sec.commandstats, &mut |o| {
        sections::write_commandstats_section(o, &snap);
    });
    append_sec(sec.latencystats, &mut |o| {
        sections::write_latencystats_section(o, &snap);
    });
    append_sec(sec.errorstats, &mut |o| {
        sections::write_errorstats_section(o, &snap);
    });
    append_sec(sec.cluster, &mut |o| {
        sections::write_cluster_section(o, ctx);
    });
    append_sec(sec.keyspace, &mut |o| {
        sections::write_keyspace_section(o, ctx);
    });
    append_sec(sec.aidb, &mut |o| aidb_section::write_aidb_section(o, ctx));

    RespValue::BulkString(Some(Bytes::from(out)))
}
