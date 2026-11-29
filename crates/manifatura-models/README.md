# manifatura-models

> **Deprecated.** This crate is now [`manifatura-providers`](https://crates.io/crates/manifatura-providers). Types and functions keep their names (`Models`, `OpenAi`, `from_env`, `ProviderConfig`): depend on `manifatura-providers` and replace `manifatura_models` with `manifatura_providers`. Through the facade, `manifatura::models` is now `manifatura::providers` and the feature `models-openai` is now `providers-openai`. This crate gets no more releases.

[![crates.io](https://img.shields.io/crates/v/manifatura-models.svg)](https://crates.io/crates/manifatura-models)
[![docs.rs](https://img.shields.io/docsrs/manifatura-models)](https://docs.rs/manifatura-models)

Model providers for [manifatura](https://crates.io/crates/manifatura): llama.cpp, built in, and any other server speaking OpenAI-compatible Chat Completions, behind one `provider/model-id` registry and streamed over SSE.

Most programs depend on [`manifatura`](https://crates.io/crates/manifatura) instead, which re-exports this crate as `manifatura::models` (`models-openai` feature, on by default).

- [API reference](https://docs.rs/manifatura-models)
- Guide: [Models](https://github.com/onatm/manifatura/blob/main/docs/models.md)
- [manifatura's README](https://github.com/onatm/manifatura#readme)

## Licence

Licensed under the [MIT licence](LICENSE).
