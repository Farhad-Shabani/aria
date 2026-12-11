{{#title Aria crate release notes and upgrades - Using Aria Libraries}}

# Changelog

[GitHub Releases](https://github.com/Farhad-Shabani/aria/releases) lists each
release's changes.

Every crate in this guide shares one version, and they release together. Keep
all your Aria crates on the same version.

## Upgrade

Before 1.0, Cargo treats a new minor version, such as 0.13 to 0.14, as a
breaking change. `cargo update` stays within your current minor version. To move
to a new one, add each crate again with its version:

```sh
cargo add aria-stt@VERSION
```

Read the release notes for the versions you skip before you upgrade.

## Check your version

To see which version your project uses:

```sh
cargo tree --invert aria-kit
```

The first line names `aria-kit` and its version. The other Aria crates match it.
