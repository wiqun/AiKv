//! 线程独占 `!Send` `Lua 5.1` 沙箱 (`LuaSandbox`), 隔离环境与 `CommandEngine` 委托.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use mlua::{HookTriggers, Lua, LuaOptions, MultiValue, StdLib, Table, Value, VmState};
use rustc_hash::FxHashMap;

use crate::common::{CommandFlags, CommandMeta, Error, Result, ScriptConfig, lookup_bytes};
use crate::engine::CommandEngine;
use crate::protocol::RespValue;
use crate::script::cache::{CachedScript, sha1_hex};
use crate::script::convert::{lua_arg_to_bytes, lua_to_resp, make_kv_table, resp_to_lua};
use crate::script::pool::ActiveFlags;
use crate::script::{bit, cjson};
use crate::storage::{StorageBatch, StoreView, TxOverlay};

const DISABLED_GLOBALS: &[&str] = &[
    "os",
    "io",
    "package",
    "debug",
    "require",
    "module",
    "dofile",
    "loadfile",
    "load",
    "loadstring",
    "getfenv",
    "setfenv",
    "collectgarbage",
    "newproxy",
    "gcinfo",
    "rawget",
    "rawset",
    "getmetatable",
    "setmetatable",
    "print",
];

/// 单次脚本执行结果.
#[derive(Debug)]
pub struct ScriptOutput {
    pub value: RespValue,
    pub batch: StorageBatch,
}

pub(crate) struct WorkerExecInput {
    pub(crate) entry: Arc<CachedScript>,
    pub(crate) view: Arc<dyn StoreView>,
    pub(crate) keys: Vec<Bytes>,
    pub(crate) argv: Vec<Bytes>,
    pub(crate) read_only: bool,
    pub(crate) flags: Arc<ActiveFlags>,
}

struct ActiveExec {
    overlay: TxOverlay<'static>,
    read_only: bool,
    resp3: bool,
    flags: Arc<ActiveFlags>,
    started: Instant,
}

struct ActiveGuardReset<'a>(&'a Rc<RefCell<Option<ActiveExec>>>);

impl Drop for ActiveGuardReset<'_> {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.0.try_borrow_mut() {
            *guard = None;
        }
    }
}

/// 线程独占 `!Send` `Lua 5.1` 沙箱实例.
pub(crate) struct LuaSandbox {
    lua: Lua,
    exec_env: Table,
    keys_tbl: Table,
    argv_tbl: Table,
    active: Rc<RefCell<Option<ActiveExec>>>,
    compiled: FxHashMap<String, mlua::Function>,
    compiled_order: VecDeque<String>,
    local_epoch: u64,
    timeout: Duration,
    max_compiled: usize,
}

fn map_lua_err(prefix: &str, e: mlua::Error) -> Error {
    Error::Script(format!("{prefix}: {e}"))
}

/// 将任意 Lua 表包装为空代理只读表 (拦截新增与覆写任何已有键).
pub(crate) fn freeze_table(lua: &Lua, backing: Table) -> Result<Table> {
    let proxy = lua
        .create_table()
        .map_err(|e| map_lua_err("readonly proxy", e))?;
    let mt = lua
        .create_table_with_capacity(0, 3)
        .map_err(|e| map_lua_err("readonly metatable", e))?;
    let deny = lua
        .create_function(|_, _: MultiValue| -> mlua::Result<()> {
            Err(mlua::Error::runtime(
                "Script attempted to modify read-only table",
            ))
        })
        .map_err(|e| map_lua_err("readonly newindex", e))?;
    mt.raw_set("__index", backing)
        .map_err(|e| map_lua_err("readonly index set", e))?;
    mt.raw_set("__newindex", deny)
        .map_err(|e| map_lua_err("readonly newindex set", e))?;
    mt.raw_set("__metatable", false)
        .map_err(|e| map_lua_err("readonly metatable lock", e))?;
    proxy
        .set_metatable(Some(mt))
        .map_err(|e| map_lua_err("readonly proxy set_metatable", e))?;
    Ok(proxy)
}

impl LuaSandbox {
    pub(crate) fn new(cfg: &ScriptConfig, engine: Arc<CommandEngine>) -> Result<Self> {
        let lua = Lua::new_with(
            StdLib::TABLE | StdLib::STRING | StdLib::MATH,
            LuaOptions::default(),
        )
        .map_err(|e| map_lua_err("failed to initialize Lua VM", e))?;

        harden_stdlib(&lua)?;
        cjson::install(&lua)?;
        bit::install(&lua)?;

        let active: Rc<RefCell<Option<ActiveExec>>> = Rc::new(RefCell::new(None));
        let frozen_redis = build_frozen_redis(&lua, engine, Rc::clone(&active))?;
        let globals = lua.globals();
        let frozen_globals = freeze_table(&lua, globals.clone())?;
        globals
            .raw_set("_G", frozen_globals.clone())
            .map_err(|e| map_lua_err("lock _G", e))?;
        globals
            .raw_set("redis", frozen_redis)
            .map_err(|e| map_lua_err("install redis", e))?;
        let env_mt = build_env_mt(&lua, &globals)?;
        let exec_env = lua
            .create_table_with_capacity(0, 4)
            .map_err(|e| map_lua_err("create exec_env", e))?;
        exec_env
            .set_metatable(Some(env_mt))
            .map_err(|e| map_lua_err("set exec_env metatable", e))?;
        let keys_tbl = lua
            .create_table_with_capacity(8, 0)
            .map_err(|e| map_lua_err("create keys_tbl", e))?;
        let argv_tbl = lua
            .create_table_with_capacity(8, 0)
            .map_err(|e| map_lua_err("create argv_tbl", e))?;

        lua.set_memory_limit(cfg.memory_limit_bytes)
            .map_err(|e| map_lua_err("failed to set memory limit", e))?;
        let timeout = Duration::from_millis(cfg.timeout_ms.max(1));
        install_exec_hook(&lua, &active, timeout);

        Ok(Self {
            lua,
            exec_env,
            keys_tbl,
            argv_tbl,
            active,
            compiled: FxHashMap::default(),
            compiled_order: VecDeque::new(),
            local_epoch: 0,
            timeout,
            max_compiled: cfg.cache_max_scripts.max(1),
        })
    }

    pub(crate) fn used_memory(&self) -> usize {
        self.lua.used_memory()
    }

    pub(crate) fn validate_syntax(&mut self, source: &[u8]) -> Result<()> {
        self.lua
            .load(source)
            .into_function()
            .map(|_| ())
            .map_err(|e| map_lua_err("Error compiling script", e))
    }

    pub(crate) fn execute(
        &mut self,
        current_epoch: u64,
        req: &WorkerExecInput,
    ) -> Result<ScriptOutput> {
        self.sync_epoch(current_epoch);
        self.ensure_compiled(&req.entry.sha1, &req.entry.source)?;
        *self.active.borrow_mut() = Some(ActiveExec {
            overlay: TxOverlay::from_arc(Arc::clone(&req.view)),
            read_only: req.read_only,
            resp3: false,
            flags: Arc::clone(&req.flags),
            started: Instant::now(),
        });
        let _reset = ActiveGuardReset(&self.active);

        self.prepare_invocation_env(&req.keys, &req.argv)
            .map_err(|e| map_lua_err("build script env", e))?;
        let func = self
            .compiled
            .get(req.entry.sha1.as_str())
            .ok_or_else(|| Error::Script("compiled script missing".into()))?;
        let call_res = func.call::<Value>(());
        self.clear_invocation_env();
        let exec_state = self.active.borrow_mut().take();

        let lua_val = match call_res {
            Ok(v) => v,
            Err(err) => {
                if matches!(err, mlua::Error::MemoryError(_)) {
                    let _ = self.lua.gc_collect();
                }
                install_exec_hook(&self.lua, &self.active, self.timeout);
                return Err(translate_runtime_error(err));
            }
        };
        let resp = lua_to_resp(lua_val)?;
        let batch = exec_state
            .map(|s| s.overlay.into_batch())
            .unwrap_or_default();
        Ok(ScriptOutput { value: resp, batch })
    }

    fn prepare_invocation_env(&self, keys: &[Bytes], argv: &[Bytes]) -> mlua::Result<()> {
        for (i, k) in keys.iter().enumerate() {
            self.keys_tbl.raw_set(i + 1, self.lua.create_string(k)?)?;
        }
        for (i, a) in argv.iter().enumerate() {
            self.argv_tbl.raw_set(i + 1, self.lua.create_string(a)?)?;
        }
        self.exec_env.raw_set("KEYS", self.keys_tbl.clone())?;
        self.exec_env.raw_set("ARGV", self.argv_tbl.clone())?;
        Ok(())
    }

    fn clear_invocation_env(&self) {
        let _ = self.exec_env.clear();
        let _ = self.keys_tbl.clear();
        let _ = self.argv_tbl.clear();
    }

    fn sync_epoch(&mut self, current_epoch: u64) {
        if self.local_epoch == current_epoch {
            return;
        }
        self.compiled.clear();
        self.compiled_order.clear();
        self.lua.expire_registry_values();
        let _ = self.lua.gc_collect();
        self.local_epoch = current_epoch;
    }

    fn ensure_compiled(&mut self, sha1: &str, source: &[u8]) -> Result<()> {
        if self.compiled.contains_key(sha1) {
            return Ok(());
        }
        let func = self
            .lua
            .load(source)
            .set_name(format!("@user_script:{sha1}"))
            .into_function()
            .map_err(|e| map_lua_err("Error compiling script", e))?;
        func.set_environment(self.exec_env.clone())
            .map_err(|e| map_lua_err("set script env", e))?;
        if self.compiled.len() >= self.max_compiled
            && let Some(old) = self.compiled_order.pop_front()
        {
            self.compiled.remove(&old);
        }
        self.compiled.insert(sha1.to_string(), func);
        self.compiled_order.push_back(sha1.to_string());
        Ok(())
    }
}

fn build_env_mt(lua: &Lua, globals: &Table) -> Result<Table> {
    let mt = lua
        .create_table_with_capacity(0, 2)
        .map_err(|e| map_lua_err("env metatable", e))?;
    mt.raw_set("__index", globals.clone())
        .map_err(|e| map_lua_err("env __index", e))?;
    mt.raw_set("__metatable", false)
        .map_err(|e| map_lua_err("env __metatable", e))?;
    Ok(mt)
}

fn build_frozen_redis(
    lua: &Lua,
    engine: Arc<CommandEngine>,
    active: Rc<RefCell<Option<ActiveExec>>>,
) -> Result<Table> {
    let redis = lua
        .create_table_with_capacity(0, 11)
        .map_err(|e| map_lua_err("redis table", e))?;
    let call_eng = Arc::clone(&engine);
    let call_st = Rc::clone(&active);
    let call_fn = lua
        .create_function(move |lua, args: MultiValue| {
            redis_dispatch(lua, &call_eng, &call_st, args, false)
        })
        .map_err(|e| map_lua_err("redis.call", e))?;
    let pcall_st = Rc::clone(&active);
    let pcall_fn = lua
        .create_function(move |lua, args: MultiValue| {
            redis_dispatch(lua, &engine, &pcall_st, args, true)
        })
        .map_err(|e| map_lua_err("redis.pcall", e))?;
    let setresp_fn = lua
        .create_function(move |_, ver: i64| {
            if ver != 2 && ver != 3 {
                return Err(mlua::Error::runtime("RESP version must be 2 or 3"));
            }
            let mut guard = active.borrow_mut();
            let Some(st) = guard.as_mut() else {
                return Err(mlua::Error::runtime("No active script execution"));
            };
            st.resp3 = ver == 3;
            Ok(())
        })
        .map_err(|e| map_lua_err("redis.setresp", e))?;

    redis
        .raw_set("call", call_fn)
        .map_err(|e| map_lua_err("set redis.call", e))?;
    redis
        .raw_set("pcall", pcall_fn)
        .map_err(|e| map_lua_err("set redis.pcall", e))?;
    redis
        .raw_set("setresp", setresp_fn)
        .map_err(|e| map_lua_err("set redis.setresp", e))?;
    install_redis_helpers(lua, &redis).map_err(|e| map_lua_err("redis helpers", e))?;
    freeze_table(lua, redis)
}

fn install_exec_hook(lua: &Lua, active: &Rc<RefCell<Option<ActiveExec>>>, timeout: Duration) {
    let active_ref = Rc::clone(active);
    let _ = lua.set_hook(
        HookTriggers::new().every_nth_instruction(10_000),
        move |_lua, _debug| {
            let Ok(guard) = active_ref.try_borrow() else {
                return Ok(VmState::Continue);
            };
            let Some(st) = guard.as_ref() else {
                return Ok(VmState::Continue);
            };
            if st.flags.is_cancelled() {
                return Err(mlua::Error::RuntimeError(
                    "Script killed by user with SCRIPT KILL.".into(),
                ));
            }
            if st.started.elapsed() >= timeout {
                return Err(mlua::Error::RuntimeError("Script timed out".into()));
            }
            Ok(VmState::Continue)
        },
    );
}

fn harden_stdlib(lua: &Lua) -> Result<()> {
    let globals = lua.globals();
    for name in DISABLED_GLOBALS {
        globals
            .set(*name, Value::Nil)
            .map_err(|e| map_lua_err("disable global", e))?;
    }
    if let Ok(string_tbl) = globals.get::<Table>("string") {
        string_tbl
            .set("dump", Value::Nil)
            .map_err(|e| map_lua_err("disable string.dump", e))?;
    }
    for lib in ["string", "table", "math"] {
        if let Ok(tbl) = globals.get::<Table>(lib) {
            let proxy = freeze_table(lua, tbl)?;
            globals
                .set(lib, proxy)
                .map_err(|e| map_lua_err("freeze stdlib table", e))?;
        }
    }
    Ok(())
}

fn install_redis_helpers(lua: &Lua, redis: &Table) -> mlua::Result<()> {
    redis.set(
        "status_reply",
        lua.create_function(|lua, msg: mlua::LuaString| {
            make_kv_table(lua, "ok", &String::from_utf8_lossy(&msg.as_bytes()))
        })?,
    )?;
    redis.set(
        "error_reply",
        lua.create_function(|lua, msg: mlua::LuaString| {
            make_kv_table(lua, "err", &String::from_utf8_lossy(&msg.as_bytes()))
        })?,
    )?;
    redis.set(
        "sha1hex",
        lua.create_function(|lua, data: mlua::LuaString| {
            lua.create_string(sha1_hex(&data.as_bytes()))
        })?,
    )?;
    redis.set("log", lua.create_function(|_, _: MultiValue| Ok(()))?)?;
    redis.set("LOG_DEBUG", 0)?;
    redis.set("LOG_VERBOSE", 1)?;
    redis.set("LOG_NOTICE", 2)?;
    redis.set("LOG_WARNING", 3)?;
    Ok(())
}

fn resolve_script_cmd(cmd_bytes: &[u8], read_only: bool) -> Result<&'static CommandMeta> {
    let Some(meta) = lookup_bytes(cmd_bytes) else {
        return Err(Error::Script(
            "Unknown Redis command called from script".into(),
        ));
    };
    if meta.flags.contains(CommandFlags::NOSCRIPT) || meta.flags.contains(CommandFlags::ADMIN) {
        return Err(Error::Script(
            "This Redis command is not allowed from script".into(),
        ));
    }
    if read_only && !meta.flags.contains(CommandFlags::READONLY) {
        return Err(Error::ReadOnly(
            "Write commands are not allowed from read-only scripts.".into(),
        ));
    }
    Ok(meta)
}

fn redis_dispatch(
    lua: &Lua,
    engine: &CommandEngine,
    active: &Rc<RefCell<Option<ActiveExec>>>,
    args: MultiValue,
    is_pcall: bool,
) -> mlua::Result<Value> {
    let mut cmd_args = Vec::with_capacity(args.len().saturating_sub(1));
    let mut iter = args.into_iter();
    let Some(cmd_val) = iter.next() else {
        return handle_cmd_err(
            lua,
            Error::Script("Please specify at least one argument for redis.call()".into()),
            is_pcall,
        );
    };
    let cmd_bytes = lua_arg_to_bytes(&cmd_val)?;
    for v in iter {
        cmd_args.push(lua_arg_to_bytes(&v)?);
    }

    let mut guard = active.borrow_mut();
    let Some(st) = guard.as_mut() else {
        return Err(mlua::Error::runtime("No active script execution"));
    };
    let meta = match resolve_script_cmd(&cmd_bytes, st.read_only) {
        Ok(m) => m,
        Err(err) => return handle_cmd_err(lua, err, is_pcall),
    };
    let resp3 = st.resp3;
    let res = engine.execute_meta_in_overlay(&mut st.overlay, meta, &cmd_args);
    if !st.overlay.is_empty() || meta.flags.contains(CommandFlags::WRITE) {
        st.flags.mark_dirty();
    }
    drop(guard);
    match res {
        Ok(resp) => resp_to_lua(lua, resp, resp3),
        Err(err) => handle_cmd_err(lua, err, is_pcall),
    }
}

fn handle_cmd_err(lua: &Lua, err: Error, is_pcall: bool) -> mlua::Result<Value> {
    let text = err.to_resp_error();
    if is_pcall {
        Ok(Value::Table(make_kv_table(lua, "err", &text)?))
    } else {
        Err(mlua::Error::RuntimeError(text))
    }
}

fn translate_runtime_error(err: mlua::Error) -> Error {
    let raw = err.to_string();
    let clean = raw.replace(['\r', '\n'], " ");
    if let Some(idx) = clean.find("READONLY ") {
        return Error::ReadOnly(clean[idx + "READONLY ".len()..].to_string());
    }
    Error::Script(format!("Error running script: {clean}"))
}
