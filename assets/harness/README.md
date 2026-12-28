# Herdr Harness

The default desktop Agents rows can show a two-column mark after the status symbol. Agy uses U+F5001, Claude Code uses U+F5002, and Codex uses the OpenAI mark at U+F5003. Other harnesses and custom layouts keep their text labels.

Install HerdrHarness.ttf and HerdrAntigravity.ttf as user fonts on the client machine. Add the following to the Ghostty profile used for Herdr and open a new window.

```ini
font-codepoint-map = U+F5001=Herdr Antigravity
font-codepoint-map = U+F5002-U+F5003=Herdr Harness
env = HERDR_HARNESS_LOGOS=1
```

Leave the environment variable unset in terminals without the fonts.

The color glyph uses antigravity-color.svg. The monochrome glyphs use antigravity.svg, claudecode.svg, and openai.svg in [Lobe Icons](https://github.com/lobehub/lobe-icons), package @lobehub/icons-static-svg 1.107.0. See [the MIT license](LICENSE).
