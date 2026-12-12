# Claude Code Fanyi

The converter and software terms are from [xidongyuandong/claude-code-fanyi](https://github.com/xidongyuandong/claude-code-fanyi/tree/ea00c57eab2a222ad72c6afcaa530587654d4bc6/mcp)
at commit `ea00c57eab2a222ad72c6afcaa530587654d4bc6` ([MIT](../LICENSE.fanyi)).
The gateway uses the same lazy conversion chains, longest matches and locked IT terms.
The [OpenCC dictionary manifest](opencc/README.md) records the upstream revision
and [Apache 2.0 license](opencc/LICENSE).

To refresh, copy the pinned repository's `mcp/chinese.mjs`, `mcp/terms` and
`mcp/opencc` together, apply the repository formatter to the JavaScript,
and run the Claude translation tests. No downloads occur at runtime.
The gateway adapts quotation protection, Markdown handling and reply language
detection from the plugin to Claude messages and SSE. It does not install a CLI hook.
