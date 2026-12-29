//! `LuaSandbox` 流水线合批执行与 `T21` 批内硬化 (`sandbox_batch`).
//!
//! - 单脚本独立 `deadline` / `cancel` 取消标记, 互不连坐;
//! - 单脚本写集字节上限 (`4 MiB`) 与整批写集字节上限 (`8 MiB`), 严防短循环触发 Raft `EntryTooLarge`;
//! - 单脚本异常/超时/取消/超限仅回滚自身 savepoint, 同批健康同伴照常提交.

use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use mlua::Value;

use super::{
    ActiveExec, ActiveGuardReset, LuaSandbox, WorkerBatchInput, install_exec_hook,
    translate_runtime_error,
};
use crate::common::{Error, Result};
use crate::script::convert::lua_to_resp_interned;
use crate::script::pool::{SlotActiveGuard, WorkerActiveSlot};
use crate::script::sandbox::ScriptBatchOutput;
use crate::storage::{StorageBatch, TxOverlay};

pub(super) const MAX_SCRIPT_WRITE_BYTES: usize = 4 * 1024 * 1024;
pub(super) const MAX_SCRIPT_BATCH_WRITE_BYTES: usize = 8 * 1024 * 1024;

impl LuaSandbox {
    pub(crate) fn execute_batch(
        &mut self,
        current_epoch: u64,
        req_id: u64,
        slot: &std::sync::Arc<WorkerActiveSlot>,
        input: &WorkerBatchInput,
    ) -> Result<ScriptBatchOutput> {
        slot.begin(req_id);
        let _slot_guard = SlotActiveGuard::new(slot);
        self.sync_epoch(current_epoch);
        *self.active.borrow_mut() = Some(ActiveExec {
            overlay: TxOverlay::from_arc(std::sync::Arc::clone(&input.view)),
            read_only: true,
            resp3: false,
            dirty: false,
            req_id,
            slot: std::sync::Arc::clone(slot),
            started: Instant::now(),
            item_deadline: None,
            item_cancel: None,
            item_write_start: 0,
            batch_committed_bytes: 0,
            args_buf: std::mem::take(&mut self.scratch_args),
            declared_keys: Vec::new(),
            fatal: None,
            warned: false,
        });
        let _reset = ActiveGuardReset(Rc::clone(&self.active));

        let mut results = Vec::with_capacity(input.items.len());
        for item in &input.items {
            if item
                .cancel
                .as_ref()
                .is_some_and(|c| c.load(Ordering::Acquire))
            {
                results.push(Err(Error::Script(
                    "Error running script: Script killed by user with SCRIPT KILL.".into(),
                )));
                continue;
            }
            if slot.is_cancelled(req_id) {
                results.push(Err(Error::Script(
                    "Error running script: Script killed by user with SCRIPT KILL.".into(),
                )));
                continue;
            }
            if item.deadline.is_some_and(|d| Instant::now() >= d) {
                results.push(Err(Error::Script(
                    "Error running script: Script timed out".into(),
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
                    st.item_deadline = item.deadline;
                    st.item_cancel = item.cancel.clone();
                    st.item_write_start = st.overlay.approx_write_bytes();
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
                self.rollback_item_savepoint(item.read_only);
                results.push(Err(super::map_lua_err("build script env", e)));
                continue;
            }
            let call_res = match self.compiled.get(&item.entry.id) {
                Some(func) => func.call::<Value>(()),
                None => {
                    self.clear_invocation_env();
                    self.rollback_item_savepoint(item.read_only);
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
                self.rollback_item_savepoint(item.read_only);
                let err = if msg.starts_with("TRYAGAIN ") {
                    Error::TryAgain(msg)
                } else {
                    Error::Script(msg)
                };
                results.push(Err(err));
                continue;
            }
            match call_res {
                Ok(lua_val) => match lua_to_resp_interned(&self.interned, lua_val) {
                    Ok(resp) => {
                        if !item.read_only
                            && let Some(st) = self.active.borrow_mut().as_mut()
                        {
                            let added = st
                                .overlay
                                .approx_write_bytes()
                                .saturating_sub(st.item_write_start);
                            st.batch_committed_bytes =
                                st.batch_committed_bytes.saturating_add(added);
                            st.overlay.commit_savepoint();
                        }
                        results.push(Ok(resp));
                    }
                    Err(err) => {
                        self.rollback_item_savepoint(item.read_only);
                        results.push(Err(err));
                    }
                },
                Err(err) => {
                    self.rollback_item_savepoint(item.read_only);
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

    fn rollback_item_savepoint(&self, read_only: bool) {
        if !read_only && let Some(st) = self.active.borrow_mut().as_mut() {
            st.overlay.rollback_savepoint();
        }
    }
}
