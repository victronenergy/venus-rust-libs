# Notes for AI coding agents

Rust libraries for Venus OS; README.md says what each crate does.

This repository is public: write only what is already public. Name no
unreleased product, feature or plan, and no repository that isn't public.
Link only public sources, such as the Venus OS wiki, docs.s2standard.org and
the public victronenergy repositories.

## Crates

Put code in the crate it belongs to:

- velib: D-Bus for any Venus OS service: the item API
  (com.victronenergy.BusItem), as client and as service, and the S2
  interface as transport. Behave as velib_python and aiovelib do; aiovelib
  is the reference. Nothing particular to one kind of service, and no S2
  logic.
- s2-evse: what an EVSE's S2 resource manager answers and decides. It does
  no I/O and knows no transport or platform; keep it so. The S2 types come
  from `s2energy`.
- evcharger: what is particular to com.victronenergy.evcharger: its paths,
  texts and the rules of what the user sets. With the feature s2, S2Evse
  joins velib's S2 interface to s2-evse and shows who steers. A service of
  another kind gets a crate of its own, not a module in velib.

## Build and test

- `rust-version` in Cargo.toml is the Rust that the Venus OS releases we
  build for ship: use nothing newer. Raise it only when they move on.
- `cargo fmt --check` and `cargo clippy --all-targets --all-features -- -D warnings`.
- `cargo test -- --include-ignored`. The ignored tests run velib against a
  private dbus-daemon, with Python services on it. They need dbus-daemon,
  python3 with dbus-fast (or dbus-next) and aiovelib on PYTHONPATH, and
  `LOCALSETTINGS` set to a checkout of victronenergy/localsettings, which
  needs dbus-python, PyGObject, lxml and psutil.
  `.github/workflows/ci.yml` sets this up.
- The tests run on the default runtime, async-io. For tokio, check that it
  builds: `cargo clippy -p velib --no-default-features --features tokio,blocking-api --all-targets -- -D warnings`,
  and the same for evcharger with `--features tokio,blocking-api`.
- GX devices are armv7: also build for `armv7-unknown-linux-gnueabihf`.

## Writing

- A doc comment says what an item is for and why, not how it works. D-Bus
  paths and service names are constants, with a link to their documentation.
- Commit titles: `<crate>: <lowercase imperative>`, such as
  `velib: time out method calls`. The body says why. AI help gets the
  trailer `Assisted-by: <agent>:<model>`.
