# anda_tinyasr

Code-only workspace crate vendoring the pure-Rust [`tinyasr`](https://github.com/dkaraush/tinyasr) engine (`v10` format, pinned upstream commit `82df8aaa266b`) without the ~1.35 GB `.tzf.gz` model blobs tracked in the upstream Git repository.

## Upstream Provenance & Licensing

- **Engine & Runtime Models**: [`dkaraush/tinyasr`](https://github.com/dkaraush/tinyasr) and [`TelegramMessenger/TinyASR`](https://huggingface.co/TelegramMessenger/TinyASR), licensed under the [Apache License 2.0](LICENSE).
- **Voice Activity Detection**: [Silero VAD](https://github.com/snakers4/silero-vad) (MIT License).
- **Primary Training Corpus Attribution**: Models were trained primarily on [YODAS v3](https://huggingface.co/datasets/espnet/yodas3) (ESPnet, [CC BY 3.0](https://creativecommons.org/licenses/by/3.0/)).
