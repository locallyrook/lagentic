# Lagentic

A desktop coding agent that runs [Rook AI's models](https://huggingface.co/rookaifr) on your own PC. It reads your project, suggests changes and runs commands, and asks you first. Built with Rust and Tauri.

![Lagentic showing a finished change and its diff](docs/screenshot.png)

*Example thread with a scripted reply.*

## Install

Download `Lagentic_x.y.z_x64-setup.exe` from the [latest release](https://github.com/locallyrook/lagentic/releases/latest) and run it. You need 64-bit Windows 10 or 11 and a GPU with Vulkan support.

The installer is not code-signed, so Windows SmartScreen may warn you. Choose **More info**, then **Run anyway**.

On first start, Lagentic looks for models you already have, or lets you download one:

| Model | Size | Based on |
|---|---|---|
| Etude | 1.8 GB | LFM3 1.7B |
| Canvas | 3.8 GB | Bonsai 27B |
| Sketch | 4.7 GB | Qwen2.5-Coder 7B |

## Good to know

- Models run in [llama.cpp](https://github.com/ggml-org/llama.cpp) on 127.0.0.1. Lagentic itself goes online only for the model list, model downloads and the llama.cpp runtime. Downloads are checksum-verified.
- It asks before it changes a file or runs a command. An approved command runs with your full user permissions, so read it first.
- There is no undo. Use git in your projects.
- One model is loaded at a time. It leaves memory after 5 idle minutes, when you press Unload, or when Lagentic closes.
- Choose where models are kept in Settings: one folder for all, or one for each. Lagentic knows a model by its file name and size, looks for missing ones on your drives once, and never overwrites a file.
- Threads, settings and the runtime are in `%LOCALAPPDATA%\ai.rook.lagentic`. For a portable copy, make a folder named `data` next to `Lagentic.exe`.
- New GGUF models from `rookaifr` appear on their own. Dropletto and Dropletto 2 are left out. To change whose models it runs, edit `OWNER` and `EXCLUDED` in `src/models.rs`.

## Building

You need Node.js, the `stable-x86_64-pc-windows-gnu` Rust toolchain, and [WinLibs](https://winlibs.com) (GCC, MSVCRT, x86_64) unpacked as `.tools/mingw64`. Then run `build.cmd`. If you have Visual Studio's C++ tools, you can use the MSVC toolchain instead: delete `rust-toolchain.toml` and `.cargo`.

`cargo test` checks the agent without loading a model.

| Path | What it holds |
|---|---|
| `src/main.rs` | Window, threads and the agent loop |
| `src/agent.rs` | File and command tools |
| `src/models.rs` | Model list, search, downloads and the local server |
| `src/job.rs` | Ends child processes with the app |
| `ui/` | Interface, plain HTML, CSS and JavaScript |

## License

MIT. The models have their own licenses, listed on their Hugging Face pages.
