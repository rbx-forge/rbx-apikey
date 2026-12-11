# rbx-apikey

This repository only holds the releases of **rbx-apikey**, so that Rokit and mise can install it by name. The source code, the issues and the documentation live in [rbx-forge/kaji](https://github.com/rbx-forge/kaji/tree/main/tools/rbx-apikey).

Documentation: <https://rbx-forge.github.io/kaji/rbx-apikey/>

## Install

With [Rokit](https://github.com/rojo-rbx/rokit):

```sh
rokit add rbx-forge/rbx-apikey
```

With [mise](https://mise.jdx.dev):

```sh
mise use --pin github:rbx-forge/rbx-apikey
```

## Where the releases come from

Each release here is a copy of the release `rbx-apikey-vX.Y.Z` of rbx-forge/kaji, with the same archives, made by kaji's release workflow. Check an archive with:

```sh
gh attestation verify rbx-apikey-v0.0.0-x86_64-pc-windows-msvc.zip --repo rbx-forge/kaji
```

Releases before 0.5.2 were built in this repository: verify those with `--repo rbx-forge/rbx-apikey`.

Report bugs and ask questions in [kaji's issues](https://github.com/rbx-forge/kaji/issues), with `rbx-apikey:` at the start of the title.
