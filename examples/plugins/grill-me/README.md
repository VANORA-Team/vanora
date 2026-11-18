# grill-me

参考实现，依赖 v1 插件宿主；当前不可直接运行。  
用途：演示无头插件 API，并作为 v1 的端到端验收样例。

## 文件

| 文件 | 说明 |
|---|---|
| `plugin.json` | manifest；`inprocess-quickjs`；`fs: true`、`session: read` |
| `index.js` | 单文件插件；命令 + 两个工具；无常驻 UI |
| [设计走查](../../../docs/plugins/examples/grill-me.md) | 流程、契约、验收 |
| [插件标准](../../../docs/plugins/standard.md) | API/manifest/权限 |

## 行为

1. `/grill-me <plan>` 命中插件命令；插件保存 plan，返回 interview prompt。
2. core 把 prompt 作为用户消息入队。
3. 模型在普通聊天中一次问一个问题。
4. 用户回答后，模型调用 `grill_record_turns` 记录。
5. 完成后模型调用 `grill_save_results`；插件用 `ctx.fs.write` 写 `GRILL-ME.md`。

没有 `ctx.ui`，没有 questionnaire；headless/TUI/RPC/server 走同一条路径。

## 权限

```json
{
  "tools": [],
  "session": "read",
  "fs": true,
  "exec": false
}
```

- 只读当前 session 信息。
- 只写 session cwd；宿主仍做 canonical path 校验。
- 不运行外部命令。

## 使用的 API

- `vanora.on("session_start" / "session_shutdown")`
- `vanora.registerCommand`
- `vanora.registerTool`
- `ctx.sessionId`
- `ctx.log`
- `ctx.fs.write`

## 验收

- `get_commands` 出现 `grill-me`，来源为插件。
- 模型工具列表出现 `grill_record_turns`、`grill_save_results`。
- `resolved` 缺 `userAnswer` 时整批拒绝。
- 保存内容包含 plan、Q&A、决定、风险、下一决策。
- `../escape.md` 和绝对路径被拒绝。
- 两个 session 并行时状态不串。
- headless/RPC/server 行为一致。

## 限制

- 无跨重启状态；最终结果必须落盘。
- 无表单/多问题 UI；一次一个问题。
- 不兼容 Pi 原版 grill-me 源码。
