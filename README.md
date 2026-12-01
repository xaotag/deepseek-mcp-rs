# deepseek-mcp

把 DeepSeek 的搜索能力接成本地 MCP server（stdio），供 codex / pi 等 agent 使用。

编译产物是**完全静态**的 x86_64 二进制：零动态依赖、无 interpreter、不依赖目标机 glibc/musl 版本，也不需要 C 工具链。

## 工具

| 工具 | 说明 |
|---|---|
| `web_search` | DeepSeek 搜索，返回标题/URL/站点/日期/权威分/摘要。注意摘要可能滞后，取版本号之类应读原始页或 API |
| `read_url` | 走 DeepSeek `/fetch` 读页面为 Markdown；失败时自动降级为直连 |
| `fetch_url` | 直连任意 URL，不经过 DeepSeek。适合 API、纯文本、以及 DeepSeek 读不了的页面 |

`read_url` / `fetch_url` 会在正文末尾附提示，帮助判断内容可信度：

```
[truncated at 50 of 12227 chars]                       # 超出 max_chars
[170 chars; short body — may be a JS-rendered page or paywall]   # 正文过短
```

这是**信息**而非失败：JS 渲染页（如 crates.io 网页）确实只有空壳，换个来源就行。

## 构建

```bash
CC_x86_64_unknown_linux_musl=musl-gcc \
  cargo build --release --target x86_64-unknown-linux-musl
```

产物：`target/x86_64-unknown-linux-musl/release/deepseek-mcp`（约 3.3M）

**为什么必须用 `rustls-no-provider`**：`reqwest` 的 `rustls` feature 自身会拉
`__rustls-aws-lc-rs`，从而引入需要 C 工具链的 `aws-lc-rs`。两个 feature 并存时
`rustls-no-provider` 不起作用。只有**去掉 `rustls`、只留 `rustls-no-provider`**，
再显式用 `ring` 作为 provider，才能得到纯 Rust 的 TLS 栈。

```toml
reqwest = { version = "0.13", default-features = false, features = ["json", "rustls-no-provider"] }
rustls  = { version = "0.23", default-features = false, features = ["ring"] }
```

对应地，`main()` 里必须手动安装 provider，否则运行时拿不到：

```rust
let _ = rustls::crypto::ring::default_provider().install_default();
```

## API key

按优先级：

1. `--keyValue <sk-...>`（也支持 `--keyValue=` / `--key-value`）
2. 环境变量 `DEEPSEEK_API_KEY`
3. `~/.config/deepseek-search/token.yml` 里的 `api_key:`
4. `fish -c 'echo $DEEPSEEK_API_KEY'`

远端主机没有 fish 或 key 文件时，用 `--keyValue` 是正路。

## 接入

MCP 客户端配置（stdio）：

```json
{
  "mcpServers": {
    "deepseek-search": {
      "command": "/path/to/deepseek-mcp",
      "args": ["--keyValue", "sk-..."],
      "env": { "DEEPSEEK_API_KEY": "sk-..." }
    }
  }
}
```

`command` 和 `args`/`env` 按需二选一。

## 测试

```bash
CC_x86_64_unknown_linux_musl=musl-gcc \
  cargo test --release --target x86_64-unknown-linux-musl
```

24 个单测，覆盖 `html_to_text`（标签配对、`</scripture>` 边界、多字节安全）、
`parse_key_arg`（四种参数形式、空值、优先级）、`clip_body`（截断与短正文提示）。

## 实现注记

`html_to_text` 是手写的单遍状态机，没有引入 HTML 解析依赖。历史上踩过三个坑，
现均有测试覆盖：

- `SKIP_TAGS` 的闭合标签一度写成 `"</script"`，而扫描器已消费 `<`，`rest` 以
  `/script>` 开头，永不相等 → 遇到 `<script>` 后永久跳过，整页正文丢失
- 退出 skip 时未重置 `in_tag`，导致 `script`/`style` 字面量漏进正文
- 用 `&rest[..n]` 做字节切片，遇到多字节字符（✅、中文）会切在码点中间 → panic。
  配合 `panic = "abort"` 会直接杀掉进程、断开 MCP 连接。现改用
  `rest.get(..n).is_some_and(..)`
