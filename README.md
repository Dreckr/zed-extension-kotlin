# zed-kotlin

Kotlin language support for [Zed](https://github.com/zed-industries/zed).

## Language Servers

### Kotlin Language Server

The [Kotlin Language Server](https://github.com/fwcd/kotlin-language-server) is an unofficial LSP for Kotlin, it is currently the most stable and popular language server for Kotlin. It is enabled by default by this extension.

#### Configuration

Workspace configuration options can be passed to the language server via lsp
settings in `settings.json`.

The following example changes the JVM target from `default` (which is 1.8) to
`17`:

```json
{
  "lsp": {
    "kotlin-language-server": {
      "settings": {
        "compiler": {
          "jvm": {
            "target": "17"
          }
        }
      }
    }
  }
}
```

The full list of workspace configuration options can be found
[here](https://github.com/fwcd/kotlin-language-server/blob/main/server/src/main/kotlin/org/javacs/kt/Configuration.kt).

### Kotlin LSP

[Kotlin LSP](https://github.com/kotlin/kotlin-lsp) is an official LSP implementation for Kotlin, built by JetBrains. It is currently pre-alpha.

#### Configuration

To use Kotlin LSP instead of the Kotlin Language Server, you must explicitly enable it in your `settings.json`:

```json
{
  "languages": {
    "Kotlin": {
      "language_servers": ["kotlin-lsp"]
    }
  }
}
```

The extension will pick up `kotlin-lsp` on your `PATH` (for example via Homebrew) or download and update `kotlin-lsp` automatically. When launched through the extension, `kotlin-lsp` is wrapped by `kotlin-lsp-proxy` to enable Go-to-Definition, Hover, and inlay hint navigation into library JARs, JDK sources, and decompiled `.class` / `.kotlin_builtins` files.

##### Inlay Hints

When Zed's inlay hints are enabled (`"inlay_hints": { "enabled": true }`), the extension enables parameter and type hints by default (`jetbrains.kotlin.hints.parameters`, `jetbrains.kotlin.hints.type.variable`, `jetbrains.kotlin.hints.type.property`, and `jetbrains.kotlin.hints.type.function.return`). You can override any setting using either nested JSON or flat VS Code–style dotted keys:

```json
{
  "inlay_hints": {
    "enabled": true
  },
  "lsp": {
    "kotlin-lsp": {
      "settings": {
        "jetbrains.kotlin.hints.parameters": false,
        "jetbrains.kotlin.hints.type.variable": true
      }
    }
  }
}
```

##### JVM Options, Arguments & Environment Variables

You can pass JVM flags via `settings.jvm_args` (either an array of strings or a space-separated string, appended to `IJ_JAVA_OPTIONS` without overwriting existing options), extra server flags via `binary.arguments` (`--stdio` is prepended automatically unless you specify `--stdio`, `--socket`, or `--unix-socket`), and environment variables via `binary.env` (such as `JAVA_HOME`, `IJ_JAVA_OPTIONS`, or `KOTLIN_LSP_PROXY_CACHED_DOC_MODE`):

```json
{
  "lsp": {
    "kotlin-lsp": {
      "binary": {
        "arguments": ["--log-level=INFO"],
        "env": {
          "JAVA_HOME": "/path/to/jdk"
        }
      },
      "settings": {
        "jvm_args": ["-Xmx4g"],
        "proxy_path": "~/path/to/kotlin-lsp-proxy"
      }
    }
  }
}
```

`settings.proxy_path` is optional and overrides the auto-downloaded `kotlin-lsp-proxy` binary (useful when testing a local build).

##### Proxy Code Actions (Opt-In)

By default, `kotlin-lsp-proxy` leaves the Code Actions menu (`Cmd+.` / `Ctrl+.`) untouched. To expose IntelliJ workspace commands inside Code Actions, enable `settings.proxy_code_actions`:

```json
{
  "lsp": {
    "kotlin-lsp": {
      "settings": {
        "proxy_code_actions": true
      }
    }
  }
}
```

When enabled, the following `Kotlin LSP: ...` actions appear in the Code Actions menu (strictly excluded from `source.organizeImports`, `quickfix`, and format-on-save):
- **Kotlin LSP: Reimport Project** (`intellij/reloadWorkspace`)
- **Kotlin LSP: Build Project** (`intellij.build`)
- **Kotlin LSP: Export Workspace (workspace.json)** (`exportWorkspace`)
- **Kotlin LSP: Clear Decompiled Source Cache** (clears cached files under `<temp>/kotlin-lsp-sources/`)
- **Kotlin LSP: Server Status** (`intellij/serverStatus`)

##### Monorepos & Nested Projects

When opening a monorepo root that has no build system directly at its root, `kotlin-lsp-proxy` automatically discovers nested Gradle (`settings.gradle(.kts)` / `build.gradle(.kts)`) and Maven (`pom.xml`) projects lazily as you open Kotlin files inside them, and dynamically imports them into `kotlin-lsp` without restarting the server. (Setting `binary.path` bypasses `kotlin-lsp-proxy`, and Bazel/Amper subprojects can be configured explicitly below.)

To pin exact subprojects up front instead of using automatic discovery, configure `initialization_options.projects` in your project's `.zed/settings.json`:

```json
{
  "lsp": {
    "kotlin-lsp": {
      "initialization_options": {
        "projects": [
          { "type": "gradle", "path": "file:///path/to/monorepo/service-a" },
          { "type": "maven", "path": "file:///path/to/monorepo/service-b" }
        ]
      }
    }
  }
}
```

##### Manual Binary Override

To use a manually extracted release without putting `kotlin-lsp` on your `PATH`, point `binary.path` to `bin/intellij-server` (or `bin/intellij-server.exe` on Windows) inside the extracted archive:

```json
{
  "lsp": {
    "kotlin-lsp": {
      "binary": {
        "path": "/path/to/kotlin-server/bin/intellij-server",
        "arguments": ["--stdio"],
        "env": {
          "IJ_JAVA_OPTIONS": "-Xmx4g"
        }
      }
    }
  }
}
```

Note that setting `lsp.kotlin-lsp.binary.path` causes Zed to launch `intellij-server` directly, bypassing `kotlin-lsp-proxy` and `settings.jvm_args` (so `--stdio` must be included in `binary.arguments` and JVM options in `binary.env.IJ_JAVA_OPTIONS`). To keep `kotlin-lsp-proxy` active with a local install, place `kotlin-lsp` on your `PATH` instead of setting `binary.path`.

## Debugging (DAP) & Testing

When `kotlin-lsp` is enabled and running through `kotlin-lsp-proxy`, the extension registers a **`Kotlin`** debug adapter powered by IntelliJ's built-in K2 Kotlin/JVM debugger (`start_debug_server`).

Open any Kotlin file in your workspace so `kotlin-lsp` is active, then click a gutter Run / Debug button or configure `.zed/debug.json`:

```json
[
  {
    "label": "Debug Main",
    "adapter": "Kotlin",
    "request": "launch",
    "file": "$ZED_FILE",
    "args": ["--verbose"],
    "vmArgs": ["-Xmx2g"]
  },
  {
    "label": "Attach JVM (5005)",
    "adapter": "Kotlin",
    "request": "attach",
    "port": 5005
  }
]
```

- **Launch (`main`):** Provide `file` (e.g. `$ZED_FILE`) or click the gutter Run / Debug button on `fun main`. `mainClass` is derived automatically for top-level `fun main` (respecting `package` and `@file:JvmName`), `object App { @JvmStatic fun main }`, and `class App { companion object { @JvmStatic fun main } }`. Inside monorepos without a root build file, `cwd` defaults to the enclosing Gradle or Maven subproject.
- **One-click Test & Kotest Run / Debug:** Click the gutter icon on JUnit (`@Test`, `@Nested`, test classes), Kotest spec classes (all 10 Kotest testing styles), or individual Kotest test blocks and groups (`describe`, `context`, `it`, `test`, `should`, `given`/`when`/`then`/`and`, `feature`/`scenario`, `expect`, StringSpec, FreeSpec, WordSpec) to run or debug directly. For test debugging, `kotlin-lsp-proxy` launches Gradle or Maven with an ephemeral JDWP debug port, streams build and test output to the Debug Console, attaches IntelliJ's debugger automatically, and cleans up the test process on disconnect. You can also run or debug the current test file via the `test current file` task.
- **Step into Library & JDK Bytecode:** Stepping into dependencies or JDK frames automatically opens cached sources when available and decompiles source-less `.class` / `jrt://` bytecode on demand through `kotlin-lsp`.
- **Attach (remote JVMs or custom runs):** Start any JVM with JDWP enabled (for example `-agentlib:jdwp=transport=dt_socket,server=y,suspend=y,address=*:5005`) and attach on port `5005`. IntelliJ Kotlin LSP attaches to `127.0.0.1:<port>`, so for remote JVMs forward the JDWP port locally (e.g. `ssh -L 5005:127.0.0.1:5005 user@host`).

## Install from source

### Prerequisites

- [Rust](https://rustup.rs/) installed via `rustup` (Zed requires a `rustup`-managed toolchain rather than Homebrew or a system package manager to compile dev extensions).
- The `wasm32-wasip2` target:

```sh
rustup target add wasm32-wasip2
```

### 1. Clone the repository

```sh
git clone -b dev https://github.com/Dreckr/zed-extension-kotlin.git
cd zed-extension-kotlin
```

### 2. Build `kotlin-lsp-proxy`

Because the proxy binary is not yet published as an upstream release asset, build it locally to enable `kotlin-lsp-proxy` features (JAR/JDK navigation and decompilation, monorepo subproject discovery, opt-in proxy code actions, and DAP/test debugging):

```sh
cd proxy
cargo build --release --locked
```

This builds `proxy/target/release/kotlin-lsp-proxy` (or `proxy\target\release\kotlin-lsp-proxy.exe` on Windows).

### 3. Load the dev extension in Zed

1. Open the Extensions view in Zed (`zed: extensions`, or `Cmd+Shift+X` / `Ctrl+Shift+X`).
2. If you already have the marketplace **Kotlin** extension installed, uninstall it first.
3. Click **Install Dev Extension** and select the cloned `zed-extension-kotlin` directory.

### 4. Configure `settings.json`

Enable `kotlin-lsp` and point `settings.proxy_path` at the locally built proxy binary (leading `~/` is supported on macOS and Linux; use an absolute path on Windows):

```json
{
  "languages": {
    "Kotlin": {
      "language_servers": ["kotlin-lsp"]
    }
  },
  "lsp": {
    "kotlin-lsp": {
      "settings": {
        "proxy_path": "/path/to/zed-extension-kotlin/proxy/target/release/kotlin-lsp-proxy"
      }
    }
  }
}
```

### Updating

After pulling new commits, rebuild `kotlin-lsp-proxy` (`cargo build --release --locked` inside `proxy/`), click **Rebuild** on the Kotlin dev extension in Zed's Extensions view, and restart the language server (`editor: restart language server`).
