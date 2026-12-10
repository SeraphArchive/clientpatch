# Design

clientpatch has two cooperating components: a Rust loader running inside the
Windows x64 game process, and a .NET WPF manager for configuration, updates,
plugins, and interop generation. They share one version and one release bundle.
This document describes implementation boundaries; it is not a user manual.

## Loader lifecycle

`src/lib.rs` gates initialization to the game process. Its CEF helpers load only
the isolation module, so browser-side storage uses the same profile.
`DllMain` disables thread notifications, arms an allocation-free IAT gate on
UnityPlayer's LoadLibrary A/W/Ex imports, and starts a worker. Configuration parsing,
runtime discovery, and module hook installation run outside the loader lock.
`src/version_proxy.rs` exports the Windows version APIs and resolves the real DLL
through the system directory obtained from Windows, avoiding a fixed installation path.

`src/bootstrap.rs` loads configuration and runs the module lifecycle defined in
`src/module.rs`:

1. Isolation runs before other native early hooks, including payload checks.
   BepInEx follows immediately because Doorstop must intercept runtime
   initialization. Platform hooks also precede the first use of GameLib.
2. Runtime readiness checks precede assembly enumeration. Corlib availability
   alone is insufficient; bootstrap also waits for the assembly count to stabilize.
   The IL2CPP early pass handles hooks that need to precede game initialization.
3. The main pass installs runtime-dependent modules after the readiness gates.
   BepInEx runs last here because setup can generate interop and restart the game.

The startup gate holds only executable GameAssembly loads, before entering the
Windows loader, until the native early pass finishes. It leaves Doorstop's
GetProcAddress import available for Doorstop's own IAT hook and verifies that
the resolver points into the loaded Doorstop module before reporting success.
This confirms the native hook is armed; it does not prove managed plugins ran.
Disabled/missing configuration, initialization errors and panics release the gate.
A 120-second timeout releases it with an error; calls from loader callouts bypass
waiting and invalidate the ordering proof to avoid a loader-lock deadlock. CEF
helpers do not arm the gate. Release restores only imports still owned by the gate.
If interop becomes current during the late pass, setup requests a clean relaunch
instead of loading Doorstop after the runtime's initialization lookup has passed.

Native library watchers queue notifications until the outermost load returns.
Loads triggered by watcher code cannot synchronously reenter a watcher, and
notifications received inside another DLL's initialization are delivered by a
worker outside the loader callout. Deferred modules are pinned and their names
checked before callbacks inspect their exports.

The IL2CPP binding and detour state live for the process lifetime. Hook installation
stores the trampoline before enabling the detour, and hook bodies fence Rust panics
so they cannot unwind through game or Win32 frames. Missing or invalid configuration
loads no modules; diagnostics remain available.

## Module boundaries

| Module | Responsibility | Source |
| --- | --- | --- |
| `steam` | Steam restart handling and optional native API stubs | `src/modules/steam/` |
| `diagnostics` | Opt-in native initialization observations and crash context | `src/modules/diagnostics.rs` |
| `lilypad` | API/platform origin redirection and response-signature handling | `src/modules/lilypad/` |
| `isolation` | Isolate registry, Unity persistent data and native GameLib storage | `src/modules/isolation/` |
| `titlebar` | Reflect observed redirect state in the game window title | `src/modules/titlebar.rs` |
| `interopdump` | Capture runtime IL2CPP inputs and manage the per-build dump cache | `src/modules/interopdump/` |
| `bepinex` | Coordinate Doorstop loading, payload setup, and interop currency | `src/modules/bepinex/` |
| `netlog` | Read-only log of Addressables request URLs and the game's own log events | `src/modules/netlog.rs` |

Modules are registered at compile time and selected by `enable = true/false` in
their own configuration sections. Missing switches default off; the shipped template
explicitly enables Steam, Lilypad, profile isolation, and titlebar, and disables
interopdump, BepInEx and netlog. `[lilypad.report]` controls Lilypad's version-reporting
subcomponent with its own `enable`; reporting requires both parent and child switches.
Legacy top-level `[report]` is migrated on read, and an explicit nested report takes
priority. Legacy `loader.modules` and `enabled`
keys are accepted only for read compatibility; explicit `enable` values take priority.
Manager saves convert the switches to the canonical per-section form.
Parsing, defaults, and validation belong in `src/config.rs`; shared native hook
installation belongs in `src/hook.rs`. Localization is supplied by the separately
distributed HbrLocalize BepInEx plugin, not a second built-in localization hook layer.

### Server redirection

The IL2CPP layer resolves fields and methods by name. It sets the API base URI,
neutralizes route overrides, and reasserts the destination at the non-generic
`PrepareHeaders` funnel. Already constructed request URIs are rewritten directly;
a UnityWebRequest send hook covers requests that bypass the first funnel.
Generic method stubs are not treated as safe native detour targets.
Requests receive the per-launch `x-lilypad-session` header used by the server's
session protocol.

With Lilypad enabled, the early IL2CPP pass hooks
`GGLSequences.Prologue.InMaintenance` to discard the official CDN maintenance
result at both prologue gates (before and after GameLib initialization). The
original download still runs; download errors retain the client's existing
handling. This does not supply Lilypad maintenance information or mark the
redirect Live. The main pass retries installation idempotently.

Native GameLib hooks rewrite the official gl-payment origin in platform configuration
strings. They do not redirect unrelated payment origins. Signing hooks support the
configured server mode; RSA public keys are converted to the client's expected
PKCS#1 representation by `keyconv.rs`.

`src/status.rs` distinguishes Pending, Live, and Failed. Installing a hook does not
prove a redirect occurred: Live requires an observed rewrite, and a platform failure
remains visible even if a later API rewrite succeeds. The titlebar consumes this state.

### Network observation

`[netlog]` installs no detours and changes no request. A watcher thread waits until
the `Logger` and `Addressables` classes are initialized, then joins two delegates the
game already invokes: it combines an observer into
`ResourceManager.WebRequestOverride` (re-attaching if the game replaces the property)
and subscribes to `Logger.onHandleLogEvent`. Each Addressables request URL is logged
as `NET`, and each game log event as `GLOG`; the game's own `Debug.LogError` reaches
only that event, not Player.log. Observer delegates copy the game delegate's class
and multicast invoker, so `Delegate.Combine` produces a valid multicast delegate.
Requests that bypass Addressables are not observed. The watcher polls with plain
memory reads and attaches to IL2CPP only while it joins a delegate: IL2CPP shutdown
waits for every attached foreground thread, so a permanently attached watcher would
keep the process alive after the game window closes.

### Profile isolation

`[isolation]` has one `enable` switch and a `suffix` identifying the profile.
The legacy `[regredirect]` table and loader-array entry remain readable. An
explicit `[isolation]` table takes precedence; manager saves use only the new name.
Suffixes accept 1-64 ASCII letters, digits, underscores, hyphens and interior
single dots. Changing the suffix selects a different profile.

The module redirects these roots to siblings with `.<suffix>.isolated` appended:

- `HKCU\Software\wfs\HeavenBurnsRed` (Unity PlayerPrefs).
- The OS LocalLow folder's `wfs/HeavenBurnsRed` directory, including all
  DeltaComm database, transaction, lock and version files, settings and catalog data.
- The OS LocalAppData folder's `GameLib` directory, including global SDK identity,
  per-application authentication databases, SQLite sidecars and other SDK state.

Native NT open/create/query/delete entry points resolve absolute and
handle-relative object names. Directory enumeration and subsequent reads/writes
use the redirected handles. Rename destinations are redirected and their parent
directories pinned with reparse traversal disabled. Links cannot bridge profiles.
All hooks are required: initialization errors or panics stop the process instead
of allowing a partially isolated login. Unsupported or unsafe storage roots fail
closed. This is application data separation, not a sandbox against hostile plugins,
direct system calls, or external programs accessing the files.

NT input names are counted by `Length`; `MaximumLength` may be zero in valid
native calls. Named-pipe handles retain native IPC semantics, including empty
handle-relative opens used by Steam. They are not filesystem profile roots.

The new namespace deliberately does not reuse the old registry-only namespace.
Official and legacy data are retained; no credentials, error flags or potentially
mismatched saves are imported automatically. First use requires login/account
transfer into the new profile. Changing paths or clearing `gglxuiderr` alone is
not a migration of old mixed state. Disabling isolation uses the original roots.

The Windows regression runs hooks in disposable child processes and checks two
profiles against an unchanged official fixture, including relative registry
opens, save transactions, file replacement, enumeration, deletion and link
rejection. These checks do not replace real-game login and switching validation.

## Manager boundaries

`ClientpatchManager.Core` contains filesystem, configuration, feed, launch, backup,
update, plugin, and interop services. `ClientpatchManager.App` supplies WPF pages,
view models, localization, theme handling, and dependency injection. Configuration
form and raw TOML editing share one document through the comment-preserving config
service. Settings changes notify cached pages through the shared settings state.

The manager creates a missing `clientpatch.toml` from `clientpatch.example.toml`.
An existing configuration is preserved. Template initialization uses a temporary
copy and a move without overwrite; bundle installation includes configuration
creation in its recoverable file transaction.

Update selection requires the version-matched Windows ZIP. Extraction and installation
both restrict it to `version.dll`, `manager.exe`, and `clientpatch/`. The installer
validates the binaries and shared version, verifies a supplied checksum, checks that
the game is stopped, and takes the installation lock. Backups and a recovery journal
protect file replacement; the version marker is committed last.

When replacing the running manager, the new bundled executable starts from staging
and waits for the old process to exit before installation. It then restarts the
installed manager. Runtime setup handoffs use the same Core services for payload
installation, interop generation, and relaunch.

## Interop generation

The runtime path captures the decrypted GameAssembly image and metadata from the
game process. The offline path runs Senbei, the compatible Il2CppDumper, and
Il2CppInterop.CLI against staged inputs. Tool releases are resolved from their own
upstream repositories, independently of the clientpatch release feed.

Currency checks compare the installed GameAssembly fingerprint, the latest dump's
build identity, and the generated interop marker. A metadata build ID derives from
decrypted metadata, not its protected on-disk representation. Generation stages a
complete assembly set and promotes it with the completion marker last; failure must
not publish a partially generated set as current. The marker also records
`assemblyListSha256`, a digest of the promoted top-level DLLs (case-insensitive name
order, staged bytes); currency still uses the build identity only. Promotion matches
asset names and extensions case-insensitively, so a differently cased stale asset is
replaced or removed rather than left beside the new set. Cache cleanup retains current or
pending inputs and avoids following directory links outside managed storage.

For runtime dump generation and deployment commands, see
[interopgen](../tools/interopgen/README.md).

## Storage and distribution

`version.dll` and `manager.exe` sit beside the game executable. clientpatch's config,
logs, dumps, and version markers belong under `clientpatch/`; BepInEx keeps its own
payload tree. Path resolution must not introduce workstation or sibling-repository
dependencies. Game binaries, keys, generated assemblies, and captures are local
inputs or outputs and are not distributed as project source.

For contributor workflows, see [development](development.md). For asset layout,
release triggers, licensing, and publication checks, see [releasing](releasing.md).
