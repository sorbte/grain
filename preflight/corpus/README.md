# preflight/corpus — 公开（非合成）语料

本目录是 `p0-residual-hardening` 任务 5.1（design D5）的公开语料抓取入口。语料内容**不入库**：默认写到仓库 `.buildtmp/public-corpus/`（gitignored）；入库的只有 provenance manifest `public-corpus-manifest.json` 和本脚本。

## 来源与许可

| 来源 | 内容 | 许可 |
|---|---|---|
| Project Gutenberg | 英文公版短篇/中篇 + 中文公版小说/戏曲（部分截断到 100KB） | public domain（美国） |
| The Rust Book（`doc.rust-lang.org/book`，`rust-lang/book`） | 英文技术章节 | MIT OR Apache-2.0 |
| Rust 程序设计语言中文版（`kaisery.github.io/trpl-zh-cn`） | 中文技术章节 | 上游/译本 MIT OR Apache-2.0 |
| NASA news feed（`nasa.gov/feed/`，链接到 `nasa.gov`/`science.nasa.gov`） | 新闻/博客条目 | public domain（US Government work） |

每条文档在 manifest 里都记录 `url`、`license`（SPDX 风格）、`licenseNote`、`sourceKind=public`、`sourceLabel`、`fetchedAt`、`sha256`、`bytes`、`title`、`language`（及 `kind`/截断信息）。manifest **不含正文内容、不含绝对路径**。

## 用法

```bash
# 抓取全量语料 + 重写 manifest（内容写 .buildtmp/public-corpus/）
python preflight/corpus/fetch-public-corpus.py [--out DIR] [--force]

# 复跑核验：重新下载 + 同一 transform + sha256 对比（失败会报错，不会假设 OK）
python preflight/corpus/fetch-public-corpus.py --verify [--manifest PATH] [--content-dir DIR]

# 自定义 manifest 位置 / 单篇上限
python preflight/corpus/fetch-public-corpus.py --manifest /tmp/manifest.json --max-bytes 100000
```

`--force` 会先清空内容目录（删除上一次的旧文档）；默认抓取会覆盖同名文件但保留其他文件。

## 复现性辅助脚本（证据生成，不手改）

```bash
# 语料内容 sha256 快照（repo-relative 路径，不含绝对路径）
python preflight/corpus/hash-corpus.py preflight/results/p0-residual-hardening/corpus/content-sha256-before.json
python preflight/corpus/hash-corpus.py preflight/results/p0-residual-hardening/corpus/content-sha256-after.json

# 断言两份公开语料 bench 报告（provenance 字段/无正文/无绝对路径/前后 hash 一致）
python preflight/corpus/validate-corpus.py
```

`validate-corpus.py` 只读 `.buildtmp/public-corpus/` + `preflight/results/p0-residual-hardening/corpus/*.json`，输出 `assertions.json`（27 checks；任一失败退出 1）。内容 sha256 前后快照一致即证明 `grain bench --corpus` 只读、未修改语料。

## 与 bench 的关系

```bash
grain bench --corpus <repo>/.buildtmp/public-corpus --json --out <evidence>.json
```

`grain bench --corpus` 只读（不复制/不修改语料，`objectBytes=0`）；语料按 `*.md` 递归读取，普通 Markdown 目录即可。测量结果写 `preflight/results/p0-residual-hardening/corpus/`，必须与 synthetic 语料分开报告（design D5；公开语料不宣称代表所有用户）。

## 当前 manifest 快照（2026-12-05）

14 docs / 477,875 bytes；语言 en 9 / zh 5；类别 technical 5 / literature 6 / news 3；2 篇截断（每篇 ≤100KB）；`--verify` 复跑 14/14 OK。该快照用于任务 5.3 的双平台 `grain bench --corpus`。
