# Contributing to git2pkg

Thanks for helping out. `git2pkg` is a small, dependency-light Rust project:
keep changes focused, deterministic and free of any network/AI calls at runtime.

## Language

Maintainer support is available in **German, Turkish and English**. The
documentation is translated into German, Turkish, Spanish and French, but that
does not imply support in those languages. Issues and security reports in other
languages are welcome; a reply may take longer or be limited to English.

## Pull requests

1. Fork the repository and create a topic branch (`fix/...`, `feat/...`).
2. Make your change and keep the commit history readable.
3. Before opening a PR, run all of these from the repository root:

   ```sh
   cargo fmt -- --check
   cargo clippy --all-targets -- -D warnings
   cargo test
   cargo build --release
   ```

4. Describe **what** changed and **why**. If you touched the UI, add a
   screenshot. If you changed generated build scripts, add a test in
   `src/core/container.rs`.

## Code style

- Rust formatting via `cargo fmt`; no hand-formatted code.
- `cargo clippy` must pass without warnings.
- Keep `src/core/` free of GUI code and keep `src/gui/` free of build logic.
- All user-facing strings belong in `src/gui/i18n.rs` — never hard-code them
  in widgets or build messages.
- New behaviour needs a unit test next to the module it touches.

## Adding a build system

1. Add a marker file to `detect_build_system()` in
   `src/core/detector.rs` (e.g. `justfile`, `build.gradle`) and a variant to
   `BuildSystem` with a stable `label()`.
2. Add its build command to `build_command()`, `binary_build_step()` and
   `package_install_step()` in `src/core/container.rs`.
3. Add a detector test and a script-generation test.

## Adding a language

1. Add the variant to `Language` in `src/gui/i18n.rs`.
2. Add it to `Language::ALL` (this drives the toolbar dropdown) and to
   `code()` / `label()`.
3. Extend `Language::detect()` with the locale prefix (`de`, `tr`, `es`, ...).
4. Add the new string to **every** `Texts::get(...)` call. The argument order
   is `EN, DE, TR, ES, FR, <new>` — keep it consistent everywhere.
5. Make sure the bundled fonts in `assets/` actually contain the glyphs of
   the new language (check with `fontTools`, not by guessing).
6. Run `cargo test`; the i18n tests catch missing translations.

## Reporting a failed build

Use the **build failure** issue template. In the app, click **Log kopieren**
(**Copy log**) and paste the full log into the issue — a screenshot of the
last line is not enough to diagnose a missing dependency.

## Checking bundled libraries

git2pkg installs what the project installs, so a project that bundles a
library ships that copy. A security fix in the distribution's shared library
does not reach such a package; the project has to update its bundled copy (or
link the system library) and the package has to be rebuilt.

A reproducible case, verified in December 2026:

```bash
# jq 1.6 pins oniguruma 6.1.3 in modules/oniguruma
git2pkg --cli https://github.com/jqlang/jq --ref=jq-1.6 --target=fedora:45

# inside the package: no libonig NEEDED, the bundled copy is 6.1.3
#   readelf -d usr/bin/jq | grep onig   -> nothing
#   usr/bin/onig-config --version       -> 6.1.3

# the distribution package links the patched shared library
#   dnf install jq oniguruma
#   ldd /usr/bin/jq | grep onig         -> libonig.so.5
#   rpm -q oniguruma                    -> 6.9.10
```

oniguruma 6.1.3 predates the fixes for CVE-2019-13224, CVE-2019-13225 (both
fixed after 6.9.2) and CVE-2019-16163 (fixed in 6.9.3). Use this check when a
report mentions a library that a project vendors; report the embedded version
and the distribution's, and say whether the project can link the system copy.

## License

By contributing you agree that your changes are licensed under
GPL-3.0-or-later.
