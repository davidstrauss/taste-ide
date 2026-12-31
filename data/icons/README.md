# Icons

Everything here is the project's own work, drawn for this app, **except**
one hammer, which `taste-build-fill-N` and `taste-build-glide-N` (a build's
tab, `editor.rs`) draw smaller over a line of their own:

| File | Source | Licence |
| --- | --- | --- |
| `hicolor/scalable/status/taste-build-symbolic.svg` | [Bootstrap Icons](https://github.com/twbs/icons) `hammer` | MIT, Copyright (c) 2019-2024 The Bootstrap Authors |

The MIT notice travels in each file's own comment, which is where it has
to stay if the file is ever copied out of here. MIT is compatible with the
project's GPL-3.0; the notice is the whole of the obligation.

`taste-ide-symbolic.svg` is the application icon
(`hicolor/scalable/apps/net.davidstrauss.Taste.svg`) in one colour: the
same four paths, laid corner to corner and with hairline gaps cut between
the leaves, because a fourteen pixel row is not 128 and one colour is not
four. Its own comment says why each of those is there.

## One ink colour

Every `*-symbolic.svg` here draws its ink in `#241f31`. GTK recolours a
symbolic icon with the theme's foreground and ignores what the file says —
measured: two icons whose sources differed rendered the same neutral grey
— so the value is invisible in the app. It is not invisible anywhere the
SVG is rendered directly: a file manager's thumbnails, a browser, a docs
page. Three files had drifted to `#2e3436` and were brought back (David,
2026-09-08: "these icons are not the same color right now. Is that
intentional in the SVG itself?").

No `<mask>`. GTK recolours a mask's white along with the ink, so on a light
theme a masked shape is masked away: the Taste IDE log's icon was invisible
there until 2026-12-24. Cut a gap into the path itself; a test in
`file_icons.rs` refuses a symbolic icon with a mask.
