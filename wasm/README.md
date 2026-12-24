# ZigZag's machine-file engine for JavaScript

Read, check, fix and convert embroidery machine files in a web page, a Web
Worker, Node 18+, Deno or a Cloudflare Worker. It's the engine ZigZag
itself uses, compiled to WebAssembly: about 380 KB, or 127 KB brotli. Files
never leave the machine it runs on.

- **Reads and writes** PES, PEC, DST, EXP, JEF and VP3
- **Reads** Zeng Hsing ZHS (HSING12), Embrilliance BE and Melco OFM
- **Checks** a file the way ZigZag's [file checker](https://zigzag.diy/tools/file-checker/)
  does, and makes the fixes that are safe to make in stitches alone

It comes from [ZigZag](https://zigzag.diy), the open-source machine embroidery
editor for Mac, Windows and Linux, and is built from the same source with
each release: [github.com/simpsoka/zigzag](https://github.com/simpsoka/zigzag)
(this package is its `wasm/` folder). Questions and bugs go to that
repository's [issues](https://github.com/simpsoka/zigzag/issues).

```sh
npm install zigzag-embroidery
```

Each ZigZag release from 0.1.21 also has the same tarball attached, with
ZigZag's version, on its
[release page](https://github.com/simpsoka/zigzag/releases).

```js
import { load } from "zigzag-embroidery";

const zz = await load();
const design = zz.read(bytes, "pes");      // Uint8Array or ArrayBuffer; "pes", ".pes" or a file name

design.info();
// { name, format, notes, stats: { stitches, colors, trims, widthMm, … },
//   threads: [{ color: "#c03030", stitches, nearest: { brother, janome }, … }] }

design.check();
// { ready: false, verdict: "Ready to sew after 2 fixes", fixes: [{ key, count, said }],
//   remaining: [...], before, after, hoopMm: [100, 100], machines: [...] }

design.write("dst");                     // converted as it was: Uint8Array
design.write("dst", { fixed: true });    // with the fixes made

for (const { color, runs } of design.stitches()) {
  for (const { trimBefore, points } of runs) {
    // points: Float32Array of x, y, x, y… in millimetres (x right, y down)
  }
}

design.free();                           // or let it be garbage collected
```

## Loading

`load()` finds `zigzag.wasm` next to `index.js`, which works with Node,
Deno, Vite, webpack 5, esbuild and plain `<script type="module">`. You can
also pass where to get the module from:

```js
await load("/assets/zigzag.wasm");                  // a URL
await load(await fetch(url));                       // a Response
await load(bytes);                                  // ArrayBuffer or Uint8Array
await load(wasmModule);                             // a WebAssembly.Module
```

In a Cloudflare Worker, import the module and pass it to `load()`:
`import wasm from "zigzag-embroidery/zigzag.wasm"`.

Each `Engine` is independent. Calls are synchronous. A large file can take
a few hundred milliseconds to read and check, so in a page, run it in a Web
Worker to keep the page responsive.

## What it fixes

`check()` reads stitches only, so it fixes only what needs no shapes:

| key     | fix |
| ------- | --- |
| `join`  | Joins blocks of the same thread sewn one after another (fewer thread changes). |
| `short` | Removes stitches under 0.1 mm, where the needle goes into the same hole twice. |
| `long`  | Splits stitches over 12.1 mm. |
| `trim`  | Cuts thread carried 3 mm or more. Not done for JEF, which has no trims. |
| `ties`  | Adds tie stitches when most pieces start or end without them. |

`remaining` lists what needs the original design, such as thread piled up
or density, and `ready` says whether the fixed file is ready to sew. Files
ZigZag itself exports come through with no fixes.

## Errors

Methods throw an `Error` whose message says what went wrong, for example
`not a PES file` or `can't write .pen files`. If the engine itself fails,
that engine stops working and every later call says so: `load()` a new one.

## The editor

`zigzag-embroidery/editor` is a much larger engine (about 6 MB, 2.5 MB
gzipped): a document you draw into, ZigZag's stitch planner, lettering, and
the machine-file writers, behind a wasm-bindgen API. Its document is held by
the editor the desktop and iPad apps share, so `run_tool(name, json)` runs
any of their commands (the tools ZigZag's agent uses: `combine_shapes`,
`align_objects`, `distort`, `simplify_design`, `fix_issues`…, objects by
index), and `issue_fixes`, `fix_issue` and `auto_fix_issues` are Fix Issues. It's what the browser
editor at [app.zigzag.diy](https://app.zigzag.diy) runs. Importing only the
main entry never loads it.

```js
import init, { Studio } from "zigzag-embroidery/editor";
await init(); // fetches editor/zigzag_editor_bg.wasm beside the module
const s = new Studio();
s.add_svg(svgText, 0, 0, 80); // centered, 80 mm wide
s.plan();
s.run_tool("combine_shapes", JSON.stringify({ objects: [0, 1], op: "unite" }));
const pes = s.export("pes");
```

`zigzag-embroidery/editor/icons.json` has ZigZag's tool and stitch-type
icons as SVG markup (name → the inside of a 24×24 SVG), to draw the same ones.

## Building

Needs Rust and its `wasm32-unknown-unknown` target, and for the editor
`wasm-bindgen-cli` at the version `wasm/editor/Cargo.toml` pins
(`EDITOR=0 wasm/build.sh` builds without it). From the repository:

```sh
wasm/build.sh                              # → wasm/pkg/, the npm package
bash packaging/web/package.sh . <version>  # build, test and pack it, as a release does
```

If [binaryen](https://github.com/WebAssembly/binaryen)'s `wasm-opt` is
installed, `build.sh` runs the module through it. Two switches change
what's in the module:

- `FEATURES=--no-default-features wasm/build.sh` leaves out the thread
  charts (`nearest` in `info()`): about 20 KB less.
- `FEATURES="--features cse" wasm/build.sh` also reads Coloreel's CSE
  files: about 100 KB more. `zz.reads` lists what a build reads.

## Testing

```sh
cd wasm
cargo test                                     # the engine, natively
node test/load.mjs pkg some.pes                # every way of loading it
node test/editor.mjs pkg                       # the editor: plan, write, read

# Every output, WebAssembly against native, byte for byte:
ZZ_CORPUS=dir ZZ_OUT=out/native cargo test --release -- --ignored corpus
node test/corpus.mjs pkg dir out/wasm
```

## License

Apache-2.0, as ZigZag.
