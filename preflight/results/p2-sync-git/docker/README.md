# 7.7 容器化真实远端验收证据

脚本：[`preflight/p2-sync-git/docker/docker-acceptance.ps1`](../../../p2-sync-git/docker/docker-acceptance.ps1)

本轮在**最终代码**（当前工作树构建的 Windows 与 Linux `grain` 二进制）上重跑了 7.7；早期代码版本的
旧产物保留在 [`legacy-early-code/`](legacy-early-code/)（仅 provenance 参考，不代表当前结论）。

运行（Windows 主机 + 本地容器运行时）：

```powershell
pwsh -File preflight/p2-sync-git/docker/docker-acceptance.ps1 `
  -GrainBin <windows-grain-bin> `
  -GrainLinuxBin <linux-grain-bin> `
  -OutDir preflight/results/p2-sync-git/docker `
  -WorkRoot <data-drive-temp-root> `
  -GiteaImage <local-git-server-image> `
  -ClientImage <local-linux-client-image> `
  -ClientGlibcDir <glibc-loader-libs-dir>
```

`-ClientImage` 可与 `-GiteaImage` 相同（都是本地已有镜像）；`-ClientGlibcDir` 可选，只在客户端镜像
不带 glibc 运行时（如 musl/Alpine）时需要。

镜像与模式说明（不写本地专属取值）：

- **未从 registry 拉取任何镜像**：真实远端容器与客户端容器都复用运行机上已有的本地镜像。
- 本轮的 Linux 客户端镜像为 musl（Alpine）系，而 Linux `grain` 二进制是 glibc 链接。脚本因此通过
  `-ClientGlibcDir` 把 glibc 的 `ld-linux`/`libc`/`libm`/`libgcc_s` 挂到客户端容器的
  `/lib64/ld-linux-x86-64.so.2` 与 `/glibc`（`LD_LIBRARY_PATH`），**直接执行**二进制（不是用 loader
  包一层），因此 `grain daemon start` 的子进程 re-exec 仍拿到真实二进制路径。
- 客户端容器要求工具：`git`、`ssh`/`ssh-keygen`/`ssh-keyscan`、`bash`、`curl`（脚本内 MCP 写入钩子用
  bash+curl，不依赖 node）。

## 结果：4/4 pass（最终代码）

| case | 结果 | detail |
|---|---|---|
| `http_two_linux_clients_roundtrip` | ✅ | 真实 Gitea HTTP 远端；两个 Linux 容器模拟 A/B：A 写→push→B pull→读；B 写→push→A pull→读 |
| `ssh_real_remote_trusted_host_key` | ✅ | 真实 Gitea SSH 远端（运行期生成的真实主机密钥）；客户端各自生成密钥并经 API 登记；脚本断言 `sync trust-host --yes` 的输出含 `SHA256:` 指纹、`.grain/known_hosts` 已写入，随后 push/pull 成功（两条独立断言，日志未记录“展示”与“写入”的先后时序）；“先展示后写”的顺序语义由单测覆盖（见 `docs/p2-sync-acceptance.md` §5） |
| `windows_linux_lf_sha256_identity` | ✅ | Windows 主机作者笔记 push 后由 Linux 容器 pull：sha256 `53FC31A9…3775D` 一致、字节 119、CR=0（跨平台 LF 契约在真实远端上的往返） |
| `real_remote_non_fast_forward_is_conflict_and_remote_unchanged` | ✅ | A/B 基于同一仓库分叉后 B push 被真实远端拒绝：脚本断言退出码非 0、stderr 含 `E_CONFLICT`、`git ls-remote` 远端 `main` 未变（本轮日志记录的退出码为 3；脚本未硬断言等于 3，exit 3 的契约由 gate 退出码对照测试覆盖） |

## 清理证明（`cleanup.json`，仅覆盖本次最终代码重跑）

- 临时数据目录（bind mount 到执行者选择的数据盘临时目录，**不在系统盘存放测试数据**）删除前约
  411.9 MB，已删除（`tempDeleted=true`）。
- 容器 `grain-p2sync-gitea` / `grain-p2sync-cli-a` / `grain-p2sync-cli-b` 全部移除；本前缀无残留
  （`containersLeftover=null`，`docker ps -a` 无本前缀容器）。
- 临时 network `grain-p2sync-net` 已删除。
- 镜像/卷增量：`imagesAdded=0`、`volumesAdded=0`、`leftoverVolumes=0`（客户端容器用 `--tmpfs /data`
  覆盖镜像的 `VOLUME /data`，且清理阶段会移除本次运行新建的匿名 volume）。
- `summary.json`/`cleanup.json` 中的镜像/卷**绝对计数**是运行机器的本地环境值，按 AGENTS §3 已替换为
  `<local-env-count>` 占位符；结果字段（`cases/passed/failed/imagesAdded/volumesAdded/leftoverVolumes`）
  未改动。

## 隐私约束与脱敏

- 仓库只收通用公开信息：`summary.json`/`cleanup.json`/`docker-acceptance.log` 在生成时即脱敏
  （镜像 tag → `<remote-image>`/`<client-image>`、本机绝对路径/盘符 → `<path>`、主机/用户名 →
  `<host>`/`<user>`；环境绝对计数 → 占位符）。日志中出现的容器/网络名是脚本固定的项目内名称。
- `docker-acceptance.log` 逐行记录本次最终代码重跑；早期代码版本的尝试日志不再与本文件混合，历史见
  `legacy-early-code/`。

## 与本地 e2e 的关系

本地 `file://` bare 仓库的 e2e 用例（`../acceptance.jsonl`）继续覆盖崩溃/窗口/调度等本机语义；
本目录只补“真实远端（HTTP/SSH）与跨主机字节一致”，两者不互相替代。
