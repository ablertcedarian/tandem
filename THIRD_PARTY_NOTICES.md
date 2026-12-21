# Third-party notices

tandem is MIT-licensed (see `LICENSE`). It includes or is derived from the third-party material
below, each under its own license.

## OpenAI Codex app-server protocol schema (Apache-2.0)

`crates/codex-proto/schema/` holds the JSON Schema of the Codex app-server protocol, generated
with `codex app-server generate-json-schema --experimental` from OpenAI Codex
(<https://github.com/openai/codex>). The Rust types in `crates/codex-proto/src/gen/` are
generated from that schema. Licensed under the Apache License, Version 2.0
(<https://www.apache.org/licenses/LICENSE-2.0>). Upstream `NOTICE`:

> OpenAI Codex
> Copyright 2025 OpenAI

## T3 Code (MIT)

The replay-fixture transcript format (`crates/tandem-fixtures`, `fixtures/`, after T3 Code's
`packages/effect-codex-app-server/src/replay.ts`) and several pieces of logic marked
"Ported from T3" in the source (for example usage limits, checkpoints and diffs, the handoff
budget, thread titles, markdown stream blocks and composer triggers) come from T3 Code
(<https://github.com/pingdotgg/t3code>), under the MIT License:

```
MIT License

Copyright (c) 2026 T3 Tools Inc.

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

## Fonts (SIL Open Font License 1.1)

Vendored as WOFF2 (Latin and Latin Extended subsets of the variable fonts, from the Fontsource
`@fontsource-variable/*` 5.3.1 packages) in `apps/ui/public/fonts/`, each with its license file:

- **Instrument Sans**: Copyright 2022 The Instrument Sans Project Authors
  (<https://github.com/Instrument/instrument-sans>). License: `apps/ui/public/fonts/OFL-InstrumentSans.txt`.
- **Bitter**: Copyright 2011 The Bitter Project Authors (<https://github.com/solmatas/BitterPro>).
  License: `apps/ui/public/fonts/OFL-Bitter.txt`.

The full license text is at <https://openfontlicense.org>.

## Package dependencies

Rust crates (see `Cargo.lock`) and npm packages (see the `package.json` / lock files under
`apps/`) are distributed under their own licenses, recorded in each package's metadata and
license files. They are fetched at build time and are not vendored in this repository.
