# Dubias scoring assets

MIT, copyright (c) 2026 xqy2006. See LICENSE and /dubias-license.txt.

Source [Ikaleio/dubias](https://github.com/Ikaleio/dubias/tree/567fb2bf8c381a30f5871a7311babc1530cb7492). The source revision, file hashes and data build are pinned in manifest.json. The seven runtime source modules including the rerank Wasm payload are byte-for-byte upstream shared files. types.ts retains only scoring types and the two declarations describe the JavaScript exports. There is no network client, proxy, API credential store, tokenizer probe or telemetry from Dubias here.

The worker loads the local detector on demand. detector.bin is a gzip stream of data/shared_detector.bin. bank.json keeps the upstream model order, names, identifiers, family, response counts, timestamp and reference hash. The ranker itself contains the fitted features, references, shortlist data, and calibration. The worker checks hashes and the full model list before scoring. The two *.fixture.json files are copied from sdk/conformance for tests and are excluded from the runtime bundle.

Update these files as one set. Check upstream licensing and WebAssembly imports, verify Git blobs against a pinned revision, regenerate the projected metadata, then run the parser, scoring and browser tests before switching images. Never fetch a new reference bank at runtime.
