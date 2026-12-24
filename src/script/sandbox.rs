//! 线程独占 `!Send` `Lua 5.1` 沙箱 (`LuaSandbox`), 隔离环境与 `CommandEngine` 委托.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use mlua::{HookTriggers, Lua, LuaOptions, MultiValue, StdLib, Table, Value, VmState};
use rustc_hash::FxHashMap;

use crate::common::{
    CommandFlags, Error, Result, ScriptConfig, ScriptKeyValidation, ServerMetrics,
};
use crate::engine::CommandEngine;
use crate::protocol::RespValue;
use crate::script::cache::{CachedScript, sha1_hex};
use crate::script::convert::{
    InternedStrings, lua_arg_to_bytes, lua_to_resp_interned, make_kv_table_interned,
    resp_to_lua_interned,
};
use crate::script::pool::{SlotActiveGuard, WorkerActiveSlot};
use crate::script::validate::{resolve_script_cmd, validate_command_access};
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

/// 流水线合批单条脚本执行输入.
pub(crate) struct BatchEvalItem {
    pub(crate) entry: Arc<CachedScript>,
    pub(crate) keys: Vec<Bytes>,
    pub(crate) argv: Vec<Bytes>,
    pub(crate) read_only: bool,
}

/// 流水线合批脚本工作线程输入.
pub(crate) struct WorkerBatchInput {
    pub(crate) view: Arc<dyn StoreView>,
    pub(crate) items: Vec<BatchEvalItem>,
}

/// 流水线合批脚本执行结果.
#[derive(Debug)]
pub(crate) struct ScriptBatchOutput {
    pub(crate) results: Vec<Result<RespValue>>,
    pub(crate) batch: StorageBatch,
}

pub(crate) struct WorkerExecInput {
    pub(crate) entry: Arc<CachedScript>,
    pub(crate) view: Arc<dyn StoreView>,
    pub(crate) keys: Vec<Bytes>,
    pub(crate) argv: Vec<Bytes>,
    pub(crate) read_only: bool,
}

struct ActiveExec {
    overlay: TxOverlay<'static>,
    read_only: bool,
    resp3: bool,
    dirty: bool,
    req_id: u64,
    slot: Arc<WorkerActiveSlot>,
    started: Instant,
    args_buf: Vec<Bytes>,
    declared_keys: Vec<Bytes>,
    fatal: Option<String>,
    warned: bool,
}

struct ActiveGuardReset(Rc<RefCell<Option<ActiveExec>>>);

impl Drop for ActiveGuardReset {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.0.try_borrow_mut() {
            *guard = None;
        }
    }
}

/// 线程独占 `!Send` `Lua 5.1` 沙箱实例.
pub(crate) struct LuaSandbox {
    lua: Lua,
    interned: InternedStrings,
    exec_env: Table,
    env_dirty: Rc<Cell<bool>>,
    keys_tbl: Table,
    argv_tbl: Table,
    active: Rc<RefCell<Option<ActiveExec>>>,
    compiled: FxHashMap<u64, mlua::Function>,
    compiled_order: VecDeque<u64>,
    scratch_args: Vec<Bytes>,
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
    pub(crate) fn new(
        cfg: &ScriptConfig,
        engine: Arc<CommandEngine>,
        metrics: Option<Arc<ServerMetrics>>,
    ) -> Result<Self> {
        let lua = Lua::new_with(
            StdLib::TABLE | StdLib::STRING | StdLib::MATH,
            LuaOptions::default(),
        )
        .map_err(|e| map_lua_err("failed to initialize Lua VM", e))?;

        harden_stdlib(&lua)?;
        cjson::install(&lua)?;
        bit::install(&lua)?;

        let interned =
            InternedStrings::new(&lua).map_err(|e| map_lua_err("intern lua strings", e))?;
        let active: Rc<RefCell<Option<ActiveExec>>> = Rc::new(RefCell::new(None));
        let frozen_redis = build_frozen_redis(
            &lua,
            engine,
            Rc::clone(&active),
            &interned,
            cfg.key_validation,
            metrics,
        )?;
        let globals = lua.globals();
        let frozen_globals = freeze_table(&lua, globals.clone())?;
        globals
            .raw_set("_G", frozen_globals.clone())
            .map_err(|e| map_lua_err("lock _G", e))?;
        globals
            .raw_set("redis", frozen_redis)
            .map_err(|e| map_lua_err("install redis", e))?;
        let keys_tbl = lua
            .create_table_with_capacity(8, 0)
            .map_err(|e| map_lua_err("create keys_tbl", e))?;
        let argv_tbl = lua
            .create_table_with_capacity(8, 0)
            .map_err(|e| map_lua_err("create argv_tbl", e))?;
        // 将 KEYS/ARGV 固定挂在只读中间层 env_base, exec_env 仅在脚本写裸全局变量时标脏并在退出时清理
        let env_base = lua
            .create_table_with_capacity(0, 2)
            .map_err(|e| map_lua_err("create env_base", e))?;
        env_base
            .raw_set(interned.keys.clone(), keys_tbl.clone())
            .map_err(|e| map_lua_err("set env_base KEYS", e))?;
        env_base
            .raw_set(interned.argv.clone(), argv_tbl.clone())
            .map_err(|e| map_lua_err("set env_base ARGV", e))?;
        let base_mt = build_env_mt(&lua, &globals)?;
        env_base
            .set_metatable(Some(base_mt))
            .map_err(|e| map_lua_err("set env_base metatable", e))?;
        let env_dirty = Rc::new(Cell::new(false));
        let env_mt = build_tracked_env_mt(&lua, &env_base, &env_dirty)?;
        let exec_env = lua
            .create_table_with_capacity(0, 4)
            .map_err(|e| map_lua_err("create exec_env", e))?;
        exec_env
            .set_metatable(Some(env_mt))
            .map_err(|e| map_lua_err("set exec_env metatable", e))?;

        lua.set_memory_limit(cfg.memory_limit_bytes)
            .map_err(|e| map_lua_err("failed to set memory limit", e))?;
        let timeout = Duration::from_millis(cfg.timeout_ms.max(1));
        install_exec_hook(&lua, &active, timeout);

        Ok(Self {
            lua,
            interned,
            exec_env,
            env_dirty,
            keys_tbl,
            argv_tbl,
            active,
            compiled: FxHashMap::default(),
            compiled_order: VecDeque::new(),
            scratch_args: Vec::with_capacity(8),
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
        req_id: u64,
        slot: &Arc<WorkerActiveSlot>,
        req: &WorkerExecInput,
    ) -> Result<ScriptOutput> {
        slot.begin(req_id);
        let _slot_guard = SlotActiveGuard::new(slot);
        self.sync_epoch(current_epoch);
        self.ensure_compiled(&req.entry)?;
        *self.active.borrow_mut() = Some(ActiveExec {
            overlay: TxOverlay::from_arc(Arc::clone(&req.view)),
            read_only: req.read_only,
            resp3: false,
            dirty: false,
            req_id,
            slot: Arc::clone(slot),
            started: Instant::now(),
            args_buf: std::mem::take(&mut self.scratch_args),
            declared_keys: req.keys.clone(),
            fatal: None,
            warned: false,
        });
        let _reset = ActiveGuardReset(Rc::clone(&self.active));

        if let Err(e) = self.prepare_invocation_env(&req.keys, &req.argv) {
            self.clear_invocation_env();
            if let Some(mut st) = self.active.borrow_mut().take() {
                st.args_buf.clear();
                self.scratch_args = st.args_buf;
            }
            if matches!(e, mlua::Error::MemoryError(_)) {
                let _ = self.lua.gc_collect();
            }
            return Err(map_lua_err("build script env", e));
        }
        let func = self
            .compiled
            .get(&req.entry.id)
            .ok_or_else(|| Error::Script("compiled script missing".into()))?;
        let call_res = func.call::<Value>(());
        self.clear_invocation_env();
        let exec_state = self.active.borrow_mut().take();
        let fatal = exec_state.as_ref().and_then(|st| st.fatal.clone());
        let mut batch = StorageBatch::new();
        if let Some(mut st) = exec_state {
            st.args_buf.clear();
            self.scratch_args = st.args_buf;
            if call_res.is_ok() && fatal.is_none() {
                batch = st.overlay.into_batch();
            }
        }
        let call_res = match (fatal, call_res) {
            (Some(msg), _) => Err(mlua::Error::RuntimeError(msg)),
            (None, res) => res,
        };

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
        let resp = lua_to_resp_interned(&self.interned, lua_val)?;
        Ok(ScriptOutput { value: resp, batch })
    }

    pub(crate) fn execute_batch(
        &mut self,
        current_epoch: u64,
        req_id: u64,
        slot: &Arc<WorkerActiveSlot>,
        input: &WorkerBatchInput,
    ) -> Result<ScriptBatchOutput> {
        slot.begin(req_id);
        let _slot_guard = SlotActiveGuard::new(slot);
        self.sync_epoch(current_epoch);
        *self.active.borrow_mut() = Some(ActiveExec {
            overlay: TxOverlay::from_arc(Arc::clone(&input.view)),
            read_only: true,
            resp3: false,
            dirty: false,
            req_id,
            slot: Arc::clone(slot),
            started: Instant::now(),
            args_buf: std::mem::take(&mut self.scratch_args),
            declared_keys: Vec::new(),
            fatal: None,
            warned: false,
        });
        let _reset = ActiveGuardReset(Rc::clone(&self.active));

        let mut results = Vec::with_capacity(input.items.len());
        for item in &input.items {
            if slot.is_cancelled(req_id) {
                results.push(Err(Error::Script(
                    "Error running script: Script killed by user with SCRIPT KILL.".into(),
                )));
                continue;
            }
            if let Err(err) = self.ensure_compiled(&item.entry) {
                results.push(Err(err));
                continue;
            }
            {
                let mut guard = self.active.borrow_mut();
                if let Some(st) = guard.as_mut() {
                    st.read_only = item.read_only;
                    st.resp3 = false;
                    st.started = Instant::now();
                    st.declared_keys = item.keys.clone();
                    st.fatal = None;
                    st.warned = false;
                    if !item.read_only {
                        st.overlay.begin_savepoint();
                    }
                }
            }
            if let Err(e) = self.prepare_invocation_env(&item.keys, &item.argv) {
                self.clear_invocation_env();
                if !item.read_only
                    && let Some(st) = self.active.borrow_mut().as_mut()
                {
                    st.overlay.rollback_savepoint();
                }
                results.push(Err(map_lua_err("build script env", e)));
                continue;
            }
            let call_res = match self.compiled.get(&item.entry.id) {
                Some(func) => func.call::<Value>(()),
                None => {
                    self.clear_invocation_env();
                    if !item.read_only
                        && let Some(st) = self.active.borrow_mut().as_mut()
                    {
                        st.overlay.rollback_savepoint();
                    }
                    results.push(Err(Error::Script("compiled script missing".into())));
                    continue;
                }
            };
            self.clear_invocation_env();
            let fatal = self
                .active
                .borrow_mut()
                .as_mut()
                .and_then(|st| st.fatal.take());
            if let Some(msg) = fatal {
                if !item.read_only
                    && let Some(st) = self.active.borrow_mut().as_mut()
                {
                    st.overlay.rollback_savepoint();
                }
                results.push(Err(Error::Script(msg)));
                continue;
            }
            match call_res {
                Ok(lua_val) => match lua_to_resp_interned(&self.interned, lua_val) {
                    Ok(resp) => {
                        if !item.read_only
                            && let Some(st) = self.active.borrow_mut().as_mut()
                        {
                            st.overlay.commit_savepoint();
                        }
                        results.push(Ok(resp));
                    }
                    Err(err) => {
                        if !item.read_only
                            && let Some(st) = self.active.borrow_mut().as_mut()
                        {
                            st.overlay.rollback_savepoint();
                        }
                        results.push(Err(err));
                    }
                },
                Err(err) => {
                    if !item.read_only
                        && let Some(st) = self.active.borrow_mut().as_mut()
                    {
                        st.overlay.rollback_savepoint();
                    }
                    if matches!(err, mlua::Error::MemoryError(_)) {
                        let _ = self.lua.gc_collect();
                    }
                    install_exec_hook(&self.lua, &self.active, self.timeout);
                    results.push(Err(translate_runtime_error(err)));
                }
            }
        }

        let exec_state = self.active.borrow_mut().take();
        let batch = if let Some(mut st) = exec_state {
            st.args_buf.clear();
            self.scratch_args = st.args_buf;
            st.overlay.into_batch()
        } else {
            StorageBatch::new()
        };
        Ok(ScriptBatchOutput { results, batch })
    }

    fn prepare_invocation_env(&self, keys: &[Bytes], argv: &[Bytes]) -> mlua::Result<()> {
        for (i, k) in keys.iter().enumerate() {
            self.keys_tbl.raw_set(i + 1, self.lua.create_string(k)?)?;
        }
        for (i, a) in argv.iter().enumerate() {
            self.argv_tbl.raw_set(i + 1, self.lua.create_string(a)?)?;
        }
        Ok(())
    }

    fn clear_invocation_env(&self) {
        if self.env_dirty.get() {
            let _ = self.exec_env.clear();
            self.env_dirty.set(false);
        }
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

    fn ensure_compiled(&mut self, entry: &CachedScript) -> Result<()> {
        if self.compiled.contains_key(&entry.id) {
            return Ok(());
        }
        let func = self
            .lua
            .load(entry.source.as_ref())
            .set_name(format!("@user_script:{}", entry.sha1))
            .into_function()
            .map_err(|e| map_lua_err("Error compiling script", e))?;
        func.set_environment(self.exec_env.clone())
            .map_err(|e| map_lua_err("set script env", e))?;
        if self.compiled.len() >= self.max_compiled
            && let Some(old) = self.compiled_order.pop_front()
        {
            self.compiled.remove(&old);
        }
        self.compiled.insert(entry.id, func);
        self.compiled_order.push_back(entry.id);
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

fn build_tracked_env_mt(lua: &Lua, env_base: &Table, dirty: &Rc<Cell<bool>>) -> Result<Table> {
    let mt = lua
        .create_table_with_capacity(0, 3)
        .map_err(|e| map_lua_err("tracked env metatable", e))?;
    let dirty_flag = Rc::clone(dirty);
    let newindex = lua
        .create_function(move |_, (tbl, k, v): (Table, Value, Value)| {
            dirty_flag.set(true);
            tbl.raw_set(k, v)
        })
        .map_err(|e| map_lua_err("tracked env __newindex", e))?;
    mt.raw_set("__index", env_base.clone())
        .map_err(|e| map_lua_err("tracked env __index", e))?;
    mt.raw_set("__newindex", newindex)
        .map_err(|e| map_lua_err("tracked env __newindex set", e))?;
    mt.raw_set("__metatable", false)
        .map_err(|e| map_lua_err("tracked env __metatable", e))?;
    Ok(mt)
}

fn build_frozen_redis(
    lua: &Lua,
    engine: Arc<CommandEngine>,
    active: Rc<RefCell<Option<ActiveExec>>>,
    interned: &InternedStrings,
    policy: ScriptKeyValidation,
    metrics: Option<Arc<ServerMetrics>>,
) -> Result<Table> {
    let redis = lua
        .create_table_with_capacity(0, 11)
        .map_err(|e| map_lua_err("redis table", e))?;
    let call_eng = Arc::clone(&engine);
    let call_st = Rc::clone(&active);
    let call_int = interned.clone();
    let call_metrics = metrics.clone();
    let call_fn = lua
        .create_function(move |lua, args: MultiValue| {
            redis_dispatch(
                lua,
                &call_eng,
                &call_st,
                &call_int,
                args,
                false,
                policy,
                call_metrics.as_deref(),
            )
        })
        .map_err(|e| map_lua_err("redis.call", e))?;
    let pcall_st = Rc::clone(&active);
    let pcall_int = interned.clone();
    let pcall_fn = lua
        .create_function(move |lua, args: MultiValue| {
            redis_dispatch(
                lua,
                &engine,
                &pcall_st,
                &pcall_int,
                args,
                true,
                policy,
                metrics.as_deref(),
            )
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
    install_redis_helpers(lua, &redis, interned).map_err(|e| map_lua_err("redis helpers", e))?;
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
            if let Some(fatal) = &st.fatal {
                return Err(mlua::Error::RuntimeError(fatal.clone()));
            }
            if st.slot.is_cancelled(st.req_id) {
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

fn install_redis_helpers(lua: &Lua, redis: &Table, interned: &InternedStrings) -> mlua::Result<()> {
    let ok_key = interned.ok.clone();
    redis.set(
        "status_reply",
        lua.create_function(move |lua, msg: mlua::LuaString| {
            make_kv_table_interned(lua, &ok_key, &String::from_utf8_lossy(&msg.as_bytes()))
        })?,
    )?;
    let err_key = interned.err.clone();
    redis.set(
        "error_reply",
        lua.create_function(move |lua, msg: mlua::LuaString| {
            make_kv_table_interned(lua, &err_key, &String::from_utf8_lossy(&msg.as_bytes()))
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

#[allow(clippy::too_many_arguments)]
fn redis_dispatch(
    lua: &Lua,
    engine: &CommandEngine,
    active: &Rc<RefCell<Option<ActiveExec>>>,
    interned: &InternedStrings,
    args: MultiValue,
    is_pcall: bool,
    policy: ScriptKeyValidation,
    metrics: Option<&ServerMetrics>,
) -> mlua::Result<Value> {
    let mut iter = args.into_iter();
    let Some(cmd_val) = iter.next() else {
        return handle_cmd_err(
            lua,
            interned,
            Error::Script("Please specify at least one argument for redis.call()".into()),
            is_pcall,
        );
    };

    let mut guard = active.borrow_mut();
    let Some(st) = guard.as_mut() else {
        return Err(mlua::Error::runtime("No active script execution"));
    };
    if let Some(fatal) = &st.fatal {
        let msg = fatal.clone();
        drop(guard);
        return Err(mlua::Error::RuntimeError(msg));
    }
    let meta = match &cmd_val {
        Value::String(s) => match resolve_script_cmd(&s.as_bytes(), st.read_only) {
            Ok(m) => m,
            Err(err) => return handle_cmd_err(lua, interned, err, is_pcall),
        },
        _ => {
            let cmd_bytes = lua_arg_to_bytes(&cmd_val)?;
            match resolve_script_cmd(&cmd_bytes, st.read_only) {
                Ok(m) => m,
                Err(err) => return handle_cmd_err(lua, interned, err, is_pcall),
            }
        }
    };
    st.args_buf.clear();
    for v in iter {
        st.args_buf.push(lua_arg_to_bytes(&v)?);
    }
    if let Err(msg) = validate_command_access(
        meta,
        &st.args_buf,
        &st.declared_keys,
        policy,
        metrics,
        &mut st.warned,
    ) {
        st.fatal = Some(msg.clone());
        drop(guard);
        return Err(mlua::Error::RuntimeError(msg));
    }
    let resp3 = st.resp3;
    let res = engine.execute_meta_in_overlay(&mut st.overlay, meta, &st.args_buf);
    st.args_buf.clear();
    if !st.dirty && (meta.flags.contains(CommandFlags::WRITE) || !st.overlay.is_empty()) {
        st.dirty = true;
        st.slot.mark_dirty(st.req_id);
    }
    drop(guard);
    match res {
        Ok(resp) => resp_to_lua_interned(lua, interned, resp, resp3),
        Err(err) => handle_cmd_err(lua, interned, err, is_pcall),
    }
}

fn handle_cmd_err(
    lua: &Lua,
    interned: &InternedStrings,
    err: Error,
    is_pcall: bool,
) -> mlua::Result<Value> {
    let text = err.to_resp_error();
    if is_pcall {
        Ok(Value::Table(make_kv_table_interned(
            lua,
            &interned.err,
            &text,
        )?))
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
