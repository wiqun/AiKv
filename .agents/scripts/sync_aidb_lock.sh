#!/usr/bin/env bash
# 临时绕过本地 .cargo/config.toml patch, 刷新 Cargo.lock 中 aidb 的上游 git 锁定提交.
set -euo pipefail

repo_root="$(git rev-parse --show-toplevel)"
cd "$repo_root"

cfg=".cargo/config.toml"
bak=".cargo/config.toml.sync_bak"

restore() {
    if [ -f "$bak" ]; then
        mv "$bak" "$cfg"
    fi
}
trap restore EXIT

if [ -f "$cfg" ]; then
    mv "$cfg" "$bak"
fi

cargo update -p aidb
