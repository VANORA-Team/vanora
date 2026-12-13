# Third-party notices

## Pinned submodules

Vanora ships code from [vanora-sandbox](https://github.com/VANORA-Team/vanora-sandbox),
[Teahouse](https://github.com/VANORA-Team/teahouse), and
[Tenon](https://github.com/VANORA-Team/tenon). All three declare GPL-3.0-or-later.
Release packages include the GPL text for each dependency and list its exact
source revision in `SOURCE.txt`.

## Microsoft MXC on Windows

The Windows executable links the [Microsoft MXC Rust SDK 1.2.0](https://crates.io/crates/mxc-sdk/1.2.0)
under the [MIT license](https://github.com/microsoft/mxc/blob/v1.2.0/LICENSE.md).
On supported Windows builds with
Microsoft telemetry routing, MXC collects required diagnostic data outside
the sandboxed command. See [MXC diagnostic data](https://github.com/microsoft/mxc/blob/v1.2.0/docs/telemetry.md)
and the [Microsoft Privacy Statement](https://privacy.microsoft.com/privacystatement).

    MIT License

    Copyright (c) Microsoft Corporation.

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
    SOFTWARE

## Session transcript storage

The former `vanora-session` crate's [JSONL transcript implementation](crates/vanora-core/src/runtime/storage/transcript)
retains its [MIT license](crates/vanora-core/src/runtime/storage/transcript/LICENSE).
Release packages include the text as `third-party-licenses/vanora-session.txt`.

## Lovely Mermaid

The TUI embeds Lovely Mermaid 0.3.3 under Apache-2.0. Its license is included
with the [bundled renderer](crates/vanora-tui/assets/lovely-mermaid.LICENSE).

## Pi

Vanora contains adaptations of the following Pi source files.

- [JSON event mapper](https://github.com/earendil-works/pi/blob/830a0a59e975ed3a4e551be18dc60d45479f5118/packages/coding-agent/src/modes/json-event.ts)
- [Light and dark themes](https://github.com/earendil-works/pi/tree/96abe9a5ad45005cae34ed1c52d42f71fc88bedc/packages/coding-agent/src/modes/interactive/theme)
- [Oklab and OKHSL conversion](https://github.com/earendil-works/pi/blob/bf8e4b953183009507e68697750179951095a60c/packages/tui/src/oklab.ts)

```text
MIT License

Copyright (c) 2025 Mario Zechner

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

## Pi v1.10.0

Vanora bundles model metadata from [pi-ai](https://www.npmjs.com/package/@earendil-works/pi-ai/v/1.10.0)
and uses the default model preferences from the
[Pi v1.10.0 model resolver](https://github.com/earendil-works/pi/blob/v1.10.0/packages/coding-agent/src/core/model-resolver.ts).

```text
MIT License

Copyright (c) 2026 Earendil Inc.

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

## Björn Ottosson's Oklab and OKHSL reference implementation

Pi's port incorporates Björn Ottosson's
[color conversion code](https://bottosson.github.io/posts/colorpicker/#source-code).

```text
Copyright (c) 2021 Björn Ottosson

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
