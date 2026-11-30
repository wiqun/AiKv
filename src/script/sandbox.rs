//! 线程独占 `!Send` `Lua 5.1` 沙箱 (`LuaSandbox`), 隔离环境与 `CommandEngine` 委托.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use mlua::{HookTriggers, Lua, LuaOptions, MultiValue, RegistryKey, StdLib, Table, Value, VmState};
use rustc_hash::FxHashMap;

use crate::common::{CommandFlags, Error, Result, ScriptConfig, lookup_bytes};
use crate::engine::CommandEngine;
use crate::protocol::RespValue;
use crate::script::cache::sha1_hex;
use crate::script::convert::{lua_arg_to_bytes, lua_to_resp, make_kv_table, resp_to_lua};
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
    pub(crate) sha1: String,
    pub(crate) source: Bytes,
    pub(crate) view: Arc<dyn StoreView>,
    pub(crate) keys: Vec<Bytes>,
    pub(crate) argv: Vec<Bytes>,
    pub(crate) read_only: bool,
    pub(crate) cancel: Arc<AtomicBool>,
    pub(crate) dirty: Arc<AtomicBool>,
}

struct ExecState<'a> {
    overlay: TxOverlay<'a>,
    read_only: bool,
    resp3: bool,
    dirty: Arc<AtomicBool>,
}

/// 线程独占 `!Send` `Lua 5.1` 沙箱实例.
pub(crate) struct LuaSandbox {
    lua: Lua,
    frozen_globals: Table,
    compiled: FxHashMap<String, RegistryKey>,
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
    pub(crate) fn new(cfg: &ScriptConfig) -> Result<Self> {
        let lua = Lua::new_with(
            StdLib::TABLE | StdLib::STRING | StdLib::MATH,
            LuaOptions::default(),
        )
        .map_err(|e| map_lua_err("failed to initialize Lua VM", e))?;

        harden_stdlib(&lua)?;
        cjson::install(&lua)?;
        bit::install(&lua)?;

        let globals = lua.globals();
        let frozen_globals = freeze_table(&lua, globals)?;
        lua.set_memory_limit(cfg.memory_limit_bytes)
            .map_err(|e| map_lua_err("failed to set memory limit", e))?;

        Ok(Self {
            lua,
            frozen_globals,
            compiled: FxHashMap::default(),
            compiled_order: VecDeque::new(),
            local_epoch: 0,
            timeout: Duration::from_millis(cfg.timeout_ms.max(1)),
            max_compiled: cfg.cache_max_scripts.max(1),
        })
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
        engine: &CommandEngine,
        current_epoch: u64,
        req: &WorkerExecInput,
    ) -> Result<ScriptOutput> {
        self.sync_epoch(current_epoch);
        let func = self.get_or_compile(&req.sha1, &req.source)?;
        self.install_exec_hook(&req.cancel);

        let state = RefCell::new(ExecState {
            overlay: TxOverlay::new(req.view.as_ref()),
            read_only: req.read_only,
            resp3: false,
            dirty: Arc::clone(&req.dirty),
        });

        let call_res = self.run_scoped_call(&func, engine, &state, req);
        self.lua.remove_hook();
        let _ = func.set_environment(self.frozen_globals.clone());
        if matches!(call_res, Err(mlua::Error::MemoryError(_))) {
            let _ = self.lua.gc_collect();
        }

        let lua_val = call_res.map_err(translate_runtime_error)?;
        let resp = lua_to_resp(lua_val)?;
        let batch = state.into_inner().overlay.into_batch();
        Ok(ScriptOutput { value: resp, batch })
    }

    fn run_scoped_call(
        &self,
        func: &mlua::Function,
        engine: &CommandEngine,
        state: &RefCell<ExecState<'_>>,
        req: &WorkerExecInput,
    ) -> mlua::Result<Value> {
        self.lua.scope(|scope| {
            let redis_tbl = self.build_redis_table(scope, engine, state)?;
            let env = self.build_invocation_env(&req.keys, &req.argv, &redis_tbl)?;
            func.set_environment(env)?;
            func.call::<Value>(())
        })
    }

    fn build_redis_table<'scope, 'env>(
        &'scope self,
        scope: &'scope mlua::Scope<'scope, 'env>,
        engine: &'scope CommandEngine,
        state: &'scope RefCell<ExecState<'_>>,
    ) -> mlua::Result<Table> {
        let redis = self.lua.create_table()?;
        let call_fn = scope.create_function(move |lua, args: MultiValue| {
            redis_dispatch(lua, engine, state, args, false)
        })?;
        let pcall_fn = scope.create_function(move |lua, args: MultiValue| {
            redis_dispatch(lua, engine, state, args, true)
        })?;
        let setresp_fn = scope.create_function(move |_, ver: i64| {
            if ver != 2 && ver != 3 {
                return Err(mlua::Error::runtime("RESP version must be 2 or 3"));
            }
            state.borrow_mut().resp3 = ver == 3;
            Ok(())
        })?;
        redis.set("call", call_fn)?;
        redis.set("pcall", pcall_fn)?;
        redis.set("setresp", setresp_fn)?;
        install_redis_helpers(&self.lua, &redis)?;
        let ro_redis =
            freeze_table(&self.lua, redis).map_err(|e| mlua::Error::runtime(e.to_string()))?;
        Ok(ro_redis)
    }

    fn build_invocation_env(
        &self,
        keys: &[Bytes],
        argv: &[Bytes],
        redis_tbl: &Table,
    ) -> mlua::Result<Table> {
        let env = self.lua.create_table()?;
        let keys_tbl = self.lua.create_table_with_capacity(keys.len(), 0)?;
        for (i, k) in keys.iter().enumerate() {
            keys_tbl.raw_set(i + 1, self.lua.create_string(k)?)?;
        }
        let argv_tbl = self.lua.create_table_with_capacity(argv.len(), 0)?;
        for (i, a) in argv.iter().enumerate() {
            argv_tbl.raw_set(i + 1, self.lua.create_string(a)?)?;
        }
        env.raw_set("KEYS", keys_tbl)?;
        env.raw_set("ARGV", argv_tbl)?;
        env.raw_set("redis", redis_tbl.clone())?;
        env.raw_set("_G", self.frozen_globals.clone())?;

        let mt = self.lua.create_table_with_capacity(0, 2)?;
        mt.raw_set("__index", self.frozen_globals.clone())?;
        mt.raw_set("__metatable", false)?;
        env.set_metatable(Some(mt))?;
        Ok(env)
    }

    fn install_exec_hook(&self, cancel: &Arc<AtomicBool>) {
        let started = Instant::now();
        let timeout = self.timeout;
        let cancel_flag = Arc::clone(cancel);
        let _ = self.lua.set_hook(
            HookTriggers::new().every_nth_instruction(10_000),
            move |_lua, _debug| {
                if cancel_flag.load(Ordering::Acquire) {
                    return Err(mlua::Error::RuntimeError(
                        "Script killed by user with SCRIPT KILL.".into(),
                    ));
                }
                if started.elapsed() >= timeout {
                    return Err(mlua::Error::RuntimeError("Script timed out".into()));
                }
                Ok(VmState::Continue)
            },
        );
    }

    fn sync_epoch(&mut self, current_epoch: u64) {
        if self.local_epoch == current_epoch {
            return;
        }
        for (_, key) in self.compiled.drain() {
            let _ = self.lua.remove_registry_value(key);
        }
        self.compiled_order.clear();
        self.lua.expire_registry_values();
        let _ = self.lua.gc_collect();
        self.local_epoch = current_epoch;
    }

    fn get_or_compile(&mut self, sha1: &str, source: &[u8]) -> Result<mlua::Function> {
        if let Some(key) = self.compiled.get(sha1) {
            return self
                .lua
                .registry_value::<mlua::Function>(key)
                .map_err(|e| map_lua_err("failed reading compiled script", e));
        }
        let func = self
            .lua
            .load(source)
            .set_name(format!("@user_script:{sha1}"))
            .into_function()
            .map_err(|e| map_lua_err("Error compiling script", e))?;
        if self.compiled.len() >= self.max_compiled
            && let Some(old) = self.compiled_order.pop_front()
            && let Some(old_key) = self.compiled.remove(&old)
        {
            let _ = self.lua.remove_registry_value(old_key);
        }
        let reg_key = self
            .lua
            .create_registry_value(func.clone())
            .map_err(|e| map_lua_err("failed caching compiled script", e))?;
        self.compiled.insert(sha1.to_string(), reg_key);
        self.compiled_order.push_back(sha1.to_string());
        Ok(func)
    }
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

fn resolve_script_cmd(cmd_bytes: &[u8], read_only: bool) -> Result<&'static str> {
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
    Ok(meta.name)
}

fn redis_dispatch(
    lua: &Lua,
    engine: &CommandEngine,
    state: &RefCell<ExecState<'_>>,
    args: MultiValue,
    is_pcall: bool,
) -> mlua::Result<Value> {
    let mut iter = args.into_iter();
    let Some(cmd_val) = iter.next() else {
        return handle_cmd_err(
            lua,
            Error::Script("Please specify at least one argument for redis.call()".into()),
            is_pcall,
        );
    };
    let cmd_bytes = lua_arg_to_bytes(&cmd_val)?;
    let mut cmd_args = Vec::new();
    for v in iter {
        cmd_args.push(lua_arg_to_bytes(&v)?);
    }

    let mut st = state.borrow_mut();
    let cmd_name = match resolve_script_cmd(&cmd_bytes, st.read_only) {
        Ok(name) => name,
        Err(err) => return handle_cmd_err(lua, err, is_pcall),
    };
    let resp3 = st.resp3;
    let res = engine.execute_in_overlay(&mut st.overlay, cmd_name, &cmd_args);
    if !st.overlay.is_empty()
        || lookup_bytes(&cmd_bytes).is_some_and(|m| m.flags.contains(CommandFlags::WRITE))
    {
        st.dirty.store(true, Ordering::Release);
    }
    drop(st);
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
