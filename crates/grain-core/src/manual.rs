//! Built-in usage manual shared by `grain skill` and MCP `kb_man`
//! (`docs/architecture.md` §7.1/§7.2). Single source of truth for both surfaces.

/// Human-readable P0 usage manual. Kept as plain text so it can be printed
/// verbatim by the CLI and returned by the `kb_man` MCP tool.
pub const SKILL_TEXT: &str = r#"Grain P0 使用手册
=================

Grain 是本地优先的个人知识库：Markdown（notes/<project>/<slug>.md）是唯一事实源，
常驻 daemon 是唯一写者。人只读；AI 通过 MCP 写入。

一、启动与状态
  grain daemon start | ensure | status | stop | restart | logs | set-port <n>
  grain doctor check [--deep] [--perf] [--fix-acl]
  grain index status [--json]
  grain settings get [key] [--json] / settings set <key> <value>
  grain mcp info [--json] / mcp rotate-token

二、读写（AI 通过 MCP；CLI 只读）
  grain notes list [--project P] [--tags a,b] [--limit N] [--offset N] [--json]
  grain notes get <path> [--json]
  grain notes search <query> [--project P] [--tags a,b] [--limit N] [--json]

  MCP 工具（仅 8 个）：kb_search, kb_get, kb_list, kb_store, kb_update,
  kb_delete, kb_rename, kb_man。写工具经同一单写者路径。

三、笔记格式
  frontmatter 必填：title, project, keywords；可选：type, tags, created, updated。
  正文 ≤8 MiB，拒绝除 \n \t \r 外的控制字符（\r 规范化为 \n）；title ≤200 字符；
  tags/keywords ≤32 项、每项 ≤200 字符；project 白名单（字母数字 -_ 与 CJK）。
  写入自动补 created/updated；kb_update 不改路径；kb_rename 同时改路径与 frontmatter。
  内容写入路径冲突自动追加 -2..-999；显式 rename 目标存在返回 E_CONFLICT。

四、检索
  主路径 Tantivy（CJK 重叠 bigram、ASCII 词/camelCase/分隔符拆分、字段权重 5/4/1，
  project 精确、tags any-match）。零命中返回 E_NOT_FOUND 并区分。
  reason=no_results          索引不 stale 且兜底完整执行，才提示“知识库没有”
  reason=index_stale          索引不完整，检索可能漏检
  reason=fallback_skipped     字面兜底未执行（配置或规模）
  reason=fallback_truncated   字面兜底被预算截断

五、恢复与清理
  grain index rebuild [--accept-external]   漂移未确认时 E_CONFLICT
  grain drift list | show <ts> | restore <ts> <path> | purge [--older-than D]
  grain trash list | restore <id> | purge [--older-than D]
  grain disk usage [--json]
  grain audit tail [--limit N] [--json] / audit summary [--json]   审计只读查询
  审计不是防篡改日志：同用户进程可改写；哈希链只能发现截断/删除。
  grain bench [--docs N] [--corpus DIR] [--corpus-source-kind synthetic|public|operator]
              [--corpus-source-label TEXT] [--corpus-license-note TEXT]
              [--out FILE] [--baseline FILE] [--tolerance X] [--json]

六、错误与退出码
  E_INVALID(2) E_NOT_FOUND(3；检索零命中为 1) E_CONFLICT(3) E_AUTH(3)
  E_BUSY(3) E_IO(3) E_UNSUPPORTED(3) E_LOCKED(3)
  stdout 只放结果，诊断走 stderr；--json 成功输出一个 JSON 对象。

七、MCP 传输
  仅 2026-07-28 stateless：HTTP POST /mcp（Bearer；含 MCP-Protocol-Version、
  Mcp-Method、Mcp-Name 头）与 `grain mcp stdio`（NDJSON，stdout 只允许协议帧）。
  旧版本客户端会被拒绝，不做 session 兼容。
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_mentions_all_p0_tools_and_honest_reasons() {
        for tool in crate::constants::KB_TOOLS {
            assert!(SKILL_TEXT.contains(tool), "manual is missing {tool}");
        }
        for reason in [
            "no_results",
            "index_stale",
            "fallback_skipped",
            "fallback_truncated",
        ] {
            assert!(
                SKILL_TEXT.contains(reason),
                "manual is missing reason {reason}"
            );
        }
        assert!(!SKILL_TEXT.contains("secret_get"));
        // Audit read-only commands + the documented non-tamper limitation are
        // part of the shared CLI/MCP manual (`§5.7`/D9).
        for needle in [
            "grain audit tail",
            "audit summary",
            "审计不是防篡改日志：同用户进程可改写；哈希链只能发现截断/删除。",
        ] {
            assert!(SKILL_TEXT.contains(needle), "manual is missing {needle}");
        }
    }
}
