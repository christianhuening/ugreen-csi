# Development

For programmers who see this repository for the first time. How the driver is used is in [the installation
guide](installation.md) and in [Operations](operations.md).

Unofficial project. Not affiliated with UGREEN.

## Where to start reading

1. [The design](superpowers/specs/2026-12-22-ugreen-csi-design.md). It decides what the driver does, and why.
   Its last section, "Corrections after the approval", lists what tests and reviews have changed since. If the
   code should do something else than the design says, the design is corrected first.
2. [The plan](superpowers/plans/2026-12-22-ugreen-csi-v1.md), by which version 1 was built.
3. `src/main.rs`, which has all commands, and then the first lines of each file. They say what it is for.

Two rules stand above everything else:

- A write that a program was told is safe has to be safe, and two nodes must never write to one volume.
- **The driver never gives a volume up by itself** while something is not written yet. Only a person may do
  that, with `ugreen-csi node abandon`.

## Layout

There is one Rust program, `ugreen-csi`, with three roles, and one container image for all of them.

| Directory | Content |
|---|---|
| `src/agent/` | The agent on the NAS. `volumes.rs` has the states of a volume, `files.rs` its files, `nvmet.rs` the kernel's NVMe target, `fence.rs` the cutting off of a node, `run.rs` the start |
| `src/controller/` | The controller. It translates the calls of Kubernetes into calls to the agent and stores nothing |
| `src/node/` | The node plugin. `volume.rs` has the steps that bring a volume to a pod and take it away, `check.rs` decides which ones are needed, `abandon.rs` is for the owner |
| `src/*.rs` | What several roles use: names, firewall tables, connection data, running other programs |
| `src/bin/` | Small programs for the VM tests, not in the image |
| `proto/` | The interfaces: CSI from Kubernetes, and our own between controller and agent |
| `deploy/` | The Compose file, the Helm chart and examples |
| `nix/` | Package, image, and the tests in virtual machines: `nix/tests/` has the tests, `nix/vm/` what they share |
| `scripts/` | What CI runs. Everything there also works on your computer |

`unsafe` code is allowed in `src/sys.rs` only. Outside of tests, `unwrap`, `expect` and `panic` are refused by
the linter.

## Build

You need Rust, for example with [rustup](https://rustup.rs), which installs the version from
`rust-toolchain.toml` by itself:

```
cargo build --locked
```

You should see `Finished`. The program is then `target/debug/ugreen-csi`. **Do not start the agent or the node
plugin on your own computer.** They change the kernel's settings, its firewall and its mounts. The tests start
them in virtual machines.

Everything else uses [Nix](https://nixos.org/download), with flakes switched on. `scripts/build-image` builds
the container image for the kind of processor that your computer has:

```
scripts/build-image image.tar.gz
```

### This repository and Nix

This Git repository uses SHA-256 for its objects. Git can work with that since version 2.29, but Nix cannot read
it. So

- write `path:` in front of a directory where Nix would otherwise ask Git, for example `nix flake show path:.`,
- **never use `path:.` in a directory that contains `target/`.** Nix copies the whole directory with all of its
  gigabytes. The scripts copy only the files that they need, so use them.

## Test

| Command | What it tests | Needs |
|---|---|---|
| `cargo test --locked` | The logic, with stand-ins for kernel and network. And the documents, see below | Rust |
| `cargo clippy --all-targets --all-features --locked` | Mistakes and style | Rust |
| `cargo fmt --check` | The format | Rust |
| `scripts/chart-test` | The Helm chart and the Compose file | Nix |
| `scripts/publish-test` | Publishing, with a registry on your computer | Nix |
| `scripts/vm-test agent node` | The named tests in virtual machines | Nix, and the right to use `/dev/kvm` |
| `scripts/image-check image.tar.gz` | The image from `scripts/build-image` | Docker |

`scripts/vm-test` writes the log of each test to `target/vm-tests/<name>.log` and ends with 0 if all have
passed. The virtual NAS runs Linux 6.18.15, the version of the real one. The names of the tests are the files in
`nix/tests`, and the first line of each says what it is about. Most take some minutes and a few GiB of memory.

### Add a test in virtual machines

1. Create `nix/tests/<name>.nix`. There is no list to change: the file is a test because it is there, and CI
   gives it a job of its own.
2. The file gets `machines`, with a NAS and two nodes at fixed addresses from `nix/vm/common.nix`, and `self`,
   this flake with the driver and the image. The smallest test looks like this:

   ```nix
   # The first line says what has to be true if this test passes.
   { machines, ... }:

   {
     nodes = { inherit (machines) nas client; };

     testScript = ''
       start_all()
       with subtest("the node reaches the NAS"):
           client.wait_until_succeeds("ping -c 1 192.0.2.10")
     '';
   }
   ```

3. Look into `nix/vm` before you write helpers. There are some for the agent, for the calls of Kubernetes and
   for the kernel's exports.
4. Run it with `scripts/vm-test <name>`.

Things to know:

- The machines have no internet access. Images and packages come from Nix, with a fixed checksum.
- Every test starts from nothing and runs beside the others. Split a test that takes much longer than five
  minutes. After 20 minutes it is stopped.
- Break the code on purpose once, and see the test fail. A test that cannot fail proves nothing.

### The documents are tested too

`src/documents.rs` checks with `cargo test` that every relative link in the documents leads somewhere, and that
the program accepts every `ugreen-csi` command that they show.

The code blocks in [installation.md](installation.md) have a comment above them, which GitHub does not show:

- `test: <name> on <nas|node|workstation>` for a block that works as it is printed. Two tests in virtual machines
  run these blocks in the order of the guide, exactly as they are, with only the names of the nodes replaced:
  `installation-guide` the whole way from the first to the last command, and `installation-guide-other-ways` the
  rest. They look for the `words in backticks` that the guide says after "You should see". On the owner's
  computer, the blocks find only the programs that the guide names at its beginning, and `cat`, `diff`, `grep`,
  `rm` and `sed`.
- `not tested: <reason>` for the others.

Keep these comments when you change the guide, and add one for every new block. The tests fail until one of them
runs the new block too: `nix/vm/guide.py` has the parts that both share.

If you add or change a message that a user can see, change [the list of messages](operations.md#messages) too.

## Versions for tests

CI runs all tests after every push. If everything has passed on the branch `main` or `v1`, it publishes a
version for tests: a container image for amd64 and arm64, and a Helm chart. The name is
`<version>-test.<number of the run>`, for example `0.1.0-test.12`. The summary of the run says how to install
it.

- A published version never changes, and there is no version with a moving name such as `latest`.
- `scripts/publish` does the work. Nobody publishes from their own computer.
- The program itself always shows the version without the number, because it is not built again for publishing.
  The number is in the tag and in a label of the image.

## Releases

**There has been no release yet, and there will be none before the driver has passed its tests on a real UGREEN
NAS:** a restart of the NAS, an update of UGOS, and the loss of a node. The design says more in "Order of work".

After that, the first release needs these steps:

1. Remove the notes that nothing has run on a real NAS yet: in `Chart.yaml` and `NOTES.txt` of the chart, in
   `nix/image.nix`, `scripts/publish`, `scripts/chart-test`, the README and the documents. Also change what they
   say about test versions, above all in [the installation guide](installation.md#2-choose-a-version) and in
   `compose.yaml`.
2. Set the version in `Cargo.toml` and `Cargo.lock`, twice in `Chart.yaml` and twice in `compose.yaml`.
   `scripts/chart-test` compares them.
3. Wait until CI has passed for this commit on `main`.
4. Start the workflow `release` by hand. That is a rehearsal, which builds everything and publishes nothing.
5. The maintainer pushes a tag such as `v0.1.0`. The workflow `release` compares it with `Cargo.toml`, looks
   whether CI has passed for the commit, publishes image and chart, and creates the release on GitHub.

The driver's name `ugreen-csi.huenix.de` never changes. It is stored in every volume of every cluster.

## Licences

The driver is under the [Apache License 2.0](../LICENSE). Do not copy code from projects under the GPL into it.
`deny.toml` lists the licences that its libraries may have. Programs under other licences, such as e2fsprogs,
are in the image as they are, and `nix/licenses.nix` collects their licence texts and the addresses of their
sources.
