//! `plugin-pack [--dev] <plugin dir>... --out <dir>` builds each Rust plugin
//! crate of the `plugins/` workspace for `wasm32-unknown-unknown`, shrinks it
//! with binaryen's `wasm-opt`, wraps the module as a component, writes
//! `<out>/<name>.wasm`, and prints its manifest as a JSON line. `--dev` keeps
//! panic messages and function names, about 38 KB more on text-replace.

use std::{
   env,
   path::{
      Path,
      PathBuf,
   },
   process::Command,
};

use misstep::{
   OptionExt,
   ResultExt,
   bail,
   report,
};
use serde::{
   Deserialize,
   Serialize,
};

const MANIFEST: &str = "sunbird:manifest";

fn main() -> misstep::Result<()> {
   misstep::install_panic_hook();
   let mut args = env::args().skip(1);
   let (mut plugins, mut out, mut build) = (Vec::new(), None, Build::Release);
   while let Some(arg) = args.next() {
      if arg == "--dev" {
         build = Build::Dev;
      } else if arg == "--out" {
         out = Some(PathBuf::from(
            args.next().context("--out needs a directory")?,
         ));
      } else {
         plugins.push(PathBuf::from(arg));
      }
   }
   let Some(out) = out.filter(|_| !plugins.is_empty()) else {
      bail!("usage: plugin-pack [--dev] <plugin dir>... --out <dir>");
   };
   std::fs::create_dir_all(&out).with_context(|| out.display().to_string())?;
   for plugin in plugins {
      let packed = pack(&plugin, &out, build).with_context(|| plugin.display().to_string())?;
      println!("{}", serde_json::to_string(&packed)?);
   }
   Ok(())
}

#[derive(Clone, Copy)]
enum Build {
   /// Panics trap with no message, and names are stripped.
   Release,
   /// Panics log their message through `log`, and traps name their frames.
   Dev,
}

/// What `sunbird_sdk::plugin!` wrote, as `web/tools/bundle-plugins.ts` lists
/// it.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
struct Manifest {
   description: String,
   version:     String,
   author:      String,
   #[serde(default, skip_serializing_if = "Option::is_none")]
   warning:     Option<String>,
   #[serde(default, skip_serializing_if = "std::ops::Not::not")]
   unlisted:    bool,
}

/// One line of output per plugin.
#[derive(Serialize)]
struct Packed {
   name:     String,
   manifest: Manifest,
}

fn pack(plugin: &Path, out: &Path, build: Build) -> misstep::Result<Packed> {
   let plugin = &std::fs::canonicalize(plugin)?;
   let name = plugin
      .file_name()
      .and_then(|name| name.to_str())
      .context("plugin directory has no name")?
      .to_owned();
   let workspace = plugin.parent().context("plugin directory has no parent")?;
   let mut target =
      env::var_os("CARGO_TARGET_DIR").map_or_else(|| workspace.join("target"), PathBuf::from);
   // Plain `cargo` so rustup reads plugins/rust-toolchain.toml. `cargo run`
   // hands its own toolchain down through `CARGO` and `RUSTUP_TOOLCHAIN`.
   let mut cargo = Command::new("cargo");
   let mut wasm_opt = Command::new(env::var_os("WASM_OPT").unwrap_or_else(|| "wasm-opt".into()));
   if matches!(build, Build::Dev) {
      // Its own target dir, since build-std rebuilds std for the other panic
      // strategy.
      target.push("dev");
      cargo
         .env(
            "CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUSTFLAGS",
            "-Cpanic=abort --cfg sunbird_dev",
         )
         .env("CARGO_PROFILE_RELEASE_STRIP", "false");
      wasm_opt.arg("-g");
   }
   let status = cargo
      .current_dir(workspace)
      .env_remove("RUSTUP_TOOLCHAIN")
      .arg("build")
      .arg("--release")
      .arg("--target=wasm32-unknown-unknown")
      .arg("--manifest-path")
      .arg(plugin.join("Cargo.toml"))
      .env("CARGO_TARGET_DIR", &target)
      .status()
      .context("running cargo")?;
   if !status.success() {
      bail!("cargo build failed with {status}");
   }
   let module_path = target
      .join("wasm32-unknown-unknown/release")
      .join(format!("{}.wasm", name.replace('-', "_")));
   let optimized = target.join(format!("{name}.opt.wasm"));
   // rustc's default wasm32 features. Enabling more would let wasm-opt emit
   // instructions the module never had.
   let status = wasm_opt
      .args([
         "-Oz",
         "--enable-bulk-memory",
         "--enable-bulk-memory-opt",
         "--enable-multivalue",
         "--enable-mutable-globals",
         "--enable-nontrapping-float-to-int",
         "--enable-reference-types",
         "--enable-sign-ext",
      ])
      .arg(&module_path)
      .arg("-o")
      .arg(&optimized)
      .status()
      .context("running wasm-opt from binaryen")?;
   if !status.success() {
      bail!("wasm-opt failed with {status}");
   }
   let module = std::fs::read(&optimized).with_context(|| optimized.display().to_string())?;
   let listed = manifest(&module)
      .context("the module has no sunbird:manifest section, call sunbird_sdk::plugin!")?
      .context("sunbird:manifest needs description, version and author")?;
   let component = wit_component::ComponentEncoder::default()
      .module(&module)
      .and_then(|encoder| encoder.validate(true).encode())
      .map_err(|err| report!("wrapping the module: {err:#}"))?;
   manifest(&component)
      .context("wrapping dropped the sunbird:manifest section")?
      .context("wrapping broke the sunbird:manifest section")?;
   std::fs::write(out.join(format!("{name}.wasm")), component)?;
   Ok(Packed {
      name,
      manifest: listed,
   })
}

fn manifest(bytes: &[u8]) -> Option<serde_json::Result<Manifest>> {
   wasmparser::Parser::new(0)
      .parse_all(bytes)
      .find_map(|payload| {
         match payload.ok()? {
            wasmparser::Payload::CustomSection(section) if section.name() == MANIFEST => {
               Some(section.data())
            },
            _ => None,
         }
      })
      .map(serde_json::from_slice::<Manifest>)
}
