# 7.7 容器化真实远端验收证据

脚本：[`preflight/p2-sync-git/docker/docker-acceptance.ps1`](../../../../p2-sync-git/docker/docker-acceptance.ps1)

运行（Windows 主机 + 容器运行时；镜像、测试数据目录与端口由执行者本地选择）：

```powershell
pwsh -File preflight/p2-sync-git/docker/docker-acceptance.ps1 `
  -GrainBin <windows-grain-bin> `
  -GrainLinuxBin <linux-grain-bin> `
  -OutDir preflight/results/p2-sync-git/docker `
  -WorkRoot <data-drive-temp-root> `
  -GiteaImage <local-git-server-image> `
  -ClientImage <local-linux-client-image>
```

镜像要求（执行者从本地已有镜像中选择）：
- 真实 git 服务镜像（HTTP + 内置 SSH + 启动时生成的真实主机密钥）；
- 带 `git`/`ssh`/`ssh-keyscan`/`node` 的 Debian 系 Linux 客户端镜像（两个客户端容器）。

## 证据时间与代码版本（重要）

- 本目录产物生成于本 change 的**早期代码版本**；此后代码、测试与文档仍有修改（review/verify 修复）。
- 因此这里的结果只代表**当时版本**的真实远端行为，**不等于“最终代码已验证”**。最终代码上的 7.7
  已在父目录重跑（见 [`../README.md`](../README.md) 与 `docs/p2-sync-acceptance.md` §3.2）；
  本目录仅作 provenance 参考，不代表当前结论。

## 结果：4/4 pass（当时版本）

| case | 结果 | detail |
|---|---|---|
| `http_two_linux_clients_roundtrip` | ✅ | 真实 HTTP 远端；两个 Linux 容器模拟 A/B：A 写→push→B pull→读；B 写→push→A pull→读 |
| `ssh_real_remote_trusted_host_key` | ✅ | 真实 SSH 远端（运行期生成的真实主机密钥）；客户端各自生成密钥并经 API 登记；脚本断言 `sync trust-host --yes` 的输出含 `SHA256:` 指纹、`.grain/known_hosts` 已写入，随后 push/pull 成功（两条独立断言，日志未记录“展示”与“写入”的先后时序；“先展示后写”的顺序语义由单测覆盖） |
| `windows_linux_lf_sha256_identity` | ✅ | Windows 主机作者笔记 push 后由 Linux 容器 pull：sha256 `53FC31A9…3775D` 一致、字节 119、CR=0（跨平台 LF 契约在真实远端上的往返） |
| `real_remote_non_fast_forward_is_conflict_and_remote_unchanged` | ✅ | A/B 基于同一仓库分叉后 B push 被真实远端拒绝：脚本断言退出码非 0、stderr 含 `E_CONFLICT`、`git ls-remote` 远端 `main` 未变（本轮日志记录的退出码为 3；脚本未硬断言等于 3；远端未变在 `1c23d2d…`） |

## 清理证明（`cleanup.json`）与镜像/卷计数口径

- 临时数据目录（bind mount 到执行者选择的数据盘临时目录，**不在系统盘存放测试数据**）删除前约
  411.9 MB，已删除（`tempDeleted=true`）。
- 容器 `grain-p2sync-gitea` / `grain-p2sync-cli-a` / `grain-p2sync-cli-b` 全部移除；本前缀无残留。
- 临时 network `grain-p2sync-net` 已删除。
- **清理证明只覆盖日志中的最后一次尝试**：`docker-acceptance.log` 末行 `images +0, volumes +0`
  对应最终尝试；`cleanup.json` 的 `imagesAdded=0`、`volumesAdded=0` 也来自最终尝试。
- `docker-acceptance.log` **首行**的 `images +26, volumes +138` 来自更早的一轮尝试（该次尝试结束时的清理），
  其增量已计入最终尝试的起始基线；因此“首行 +26/+138”与“最终尝试新增 0”并不矛盾，但**不能**用最终
  尝试的 0 增量去声称“整个验收过程从未拉新镜像/从未产生 volume”。
- `summary.json`/`cleanup.json` 中的镜像/卷**绝对计数**是运行机器的本地环境值，按 AGENTS §3 已替换为
  `<local-env-count>` 占位符（结果字段 `cases/passed/failed/imagesAdded/volumesAdded` 未改动）。

## 隐私约束与本次产物的处理

- 仓库只收通用公开信息。本目录的 `summary.json` / `cleanup.json` / `docker-acceptance.log`
  生成于仓库隐私规则收紧之前，本次已做**机械化脱敏**：本地镜像 tag → `<remote-image>` /
  `<client-image>`、本机绝对路径/盘符 → `<path>`、与本测试无关的本机容器列表移除；所有结果字段
  （case/status/detail/sha256/退出码/清理增量）保持原样，未改动任何结论。
- 脚本已改为在生成时自动脱敏（镜像 tag、路径、主机/用户名、URL userinfo）；后续重跑不需要再手工处理。

## 与本地 e2e 的关系

本地 `file://` bare 仓库的 e2e 用例（`../../acceptance.jsonl`）继续覆盖崩溃/窗口/调度等本机语义；
本目录只补“真实远端（HTTP/SSH）与跨主机字节一致”，两者不互相替代。
