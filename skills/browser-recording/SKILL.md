---
name: browser-recording
description: Capture a browser flow as an ordered screenshot sequence (and a GIF when ffmpeg exists) as evidence for transitions and multi-step interactions that one still cannot prove. Use when asked for a demo capture, or when a UI change involves motion or a wizard.
triggers: screen recording, gif, record a video, demo capture, capture the flow, capture the animation
---

# Browser Recording: sequence evidence for UI flows

One still frame cannot prove sequence correctness. When a UI change is a
multi-step flow (wizard, modal open and close, form validation), capture each
step. Do not record a change a single screenshot already covers.

## Capture

1. Serve the branch for real (the actual dev server, never a fixture or mock) and
   make sure its `host:port` is listed under `[browser] local_origins`.
2. `navigate`, then for each step: do the action (`click`, `type`, `press_key`),
   `wait_for` the text that proves the step finished, then `screenshot`. Name the
   step in your notes as you go; the tool saves each image under
   `~/.dev-team/browser/screenshots/`.
3. Screenshots are refused on pages with a password box or filled secret field.
   Capture those steps with `snapshot` text instead and say so.

## Assemble (optional)

With ffmpeg available, a GIF of the saved frames:

```bash
ffmpeg -y -framerate 1 -pattern_type glob -i 'shot-*.png' -vf "scale=960:-1:flags=lanczos" flow.gif
```

Copy only the frames of this flow into a scratch folder first so the glob does not
pick up unrelated shots.

## Provenance line

Embed the result with a line saying how it was produced:

```
captured from <full-SHA> · <tree/origin> · real dev server, no fixtures
```

The line discloses provenance rather than proving it; the real check is a reviewer
re-running from that SHA. Stills are not video: say "sequence of N screenshots",
not "recording".
