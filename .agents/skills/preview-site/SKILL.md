---
name: preview-site
description: >
  Use this skill when changing or reviewing Tau's static site under site/ and
  needing visual verification of layout, spacing, colors, alignment, desktop
  rendering, mobile rendering, or screenshot-based regressions.
user-invocable: true
---

# Preview Site

Take a headless browser screenshot of `site/index.html` to visually inspect layout, colors, spacing, and alignment.

## Steps

1. Run headless Chromium to capture a full-page screenshot:

```bash
chromium --headless \
  --screenshot=/tmp/tau-site-preview.png \
  --window-size=1280,4000 \
  --disable-gpu --no-sandbox \
  "file://$(pwd)/site/index.html"
```

2. Read the screenshot image at `/tmp/tau-site-preview.png` using the Read tool -- it supports images natively.

3. Inspect the rendering and report any issues with layout, alignment, spacing, colors, or font consistency.

4. Clean up: `rm /tmp/tau-site-preview.png`

## Notes

- The `--window-size=1280,4000` height should be tall enough to capture the full page without scrolling. Increase if the page grows.
- Chromium will emit dbus/vaapi warnings on headless servers -- these are harmless and can be ignored.
- For mobile layout testing, use `--window-size=375,2000`.
- If the terminal itself changed, follow the [tau-dpc capture recipe](../../../site/README.md#refresh-the-terminal-preview) first and verify that both previews include the entire terminal.
