# Building Twizzler

## Requirements

This build process has been tested on an Ubuntu 22.04, WSL 2.0, and
MacOS. Ensure rustup is installed on your machine as we build our own
toolchain during the build, and link the result through rustup for
easier invocation of the Rust compiler.

To build a boot image, you'll need the limine bootloader installed. In particular, we need the EFI
code to help boot Twizzler through their boot protocol.

To run qemu through the build system, you'll need qemu installed.

All packages can be installed using our install script (`./init.sh`); if that fails
please create an issue detailing what happened.

## WSL Setup

WSL needs additional setup to enable KVM virtualization:

1. **Enable nested virtualization** - Add to `.wslconfig` in your Windows user directory (you may have to create the file):
   ```
   [wsl2]
   nestedVirtualization=true
   ```

2. **Add yourself to `kvm` group** - In WSL:
   ```
   sudo usermod -a -G kvm ${USER}
   ```

3. **Change default group of `/dev/kvm`** - Add to `/etc/wsl.conf` in WSL:
   ```
   [boot]
   command = /bin/bash -c 'chown -v root:kvm /dev/kvm && chmod 660 /dev/kvm'
   ```

4. **Restart WSL**
   ```
   wsl --shutdown
   ```

## Overview

Installing the tools:
  1. Run the install script `./init.sh`
  2. Install Rust https://www.rust-lang.org/tools/install

Note that you'll need mke2fs (typically found in e2fsprogs). Most Linux installations should already have this
command available. On MacOS, with brew, it can be installed with `brew install e2fsprogs`.

Note that we depend on the system LLVM for some initial bindgen commands. The minimum version for this is 18.

On ubuntu, this can be selected for building twizzler by env vars: `export LLVM_CONFIG_PATH=/usr/bin/llvm-config-18`.
- Note that its possible for the build system to work without this export, but if something is broken and you havent done this step, its best to start here.

See here: https://apt.llvm.org/ for install instructions. You may need to `export LLVM_CONFIG_PATH=/usr/bin/llvm-config-18`.


Building Twizzler is done in several steps:

  0. Building xtask.
  1. Fetching/Building the toolchain.
  2. (optional) Building third-party ports.
  3. Building Twizzler itself.

Fortunately, step 0 is handled automatically whenever we try to do anything. That's because xtask is
the "build system orchestrator". Essentially, building Twizzler requires using the right toolchain,
target specification, and compile flags at the right times, so we've placed that complexity in an
automation tool to make builds easier. To get an idea of what xtask is doing, you can run
`cargo xtask --help`. Note that this repo's cargo config provides aliases for the common commands,
as we will see below. In fact, it's advisable to NOT use the default cargo commands, and instead run
everything through xtask.

## Step 1: Toolchain

First we can try pulling down the Twizzler toolchain, which will only fail if there isnt a toolchain
built for your specific OS/Arch combination.

```
cd where/you/cloned/twizzler
./init.sh 
cargo toolchain pull
```

If this step succeeds, move on to step 2.

If not, please make an issue requesting support for your OS/architecture combination,
and in the meantime do the following to use a locally compiled toolchain.

Warning! This will take around 1-3 hours depending on your machine, as well as
requiring 50 gigs of free storage for that duration. Make some tea while you wait.

```
cd where/you/cloned/twizzler
git submodule update --init --recursive
cargo toolchain bootstrap
```

This will compile llvm and bootstrap the rust compiler, both
of which take a long time. At the end, you should see a "ready!" message.

## Step 2: (optional) Building third-party ports.

This step is optional, but provides additional common utilities for the Twizzler system.
They are built optimized by default; pass `--profile debug` to `cargo toolchain ports` for unoptimized builds with debug info.

Currently supported ports include:

 * zlib (required for all)
 * ncurses
 * psl (required for curl)
 * openssl (required for curl and python3)
 * llvm
 * python3 
 * binutils (not including ld, as we use llvm-ld)
 * curl

This list can also be viewed by running ```cargo toolchain ports```.

Any of these may be compiled and installed into the sysroot by running

```cargo toolchain ports <port-name>...```

Running `cargo toolchain ports @all` will install all currently supported ports.

Important: after compiling any ports, you must update the disk image with
`cargo xtask disk -f reset`.

See [Ports documentation](Ports.md) for more info.

## Step 3: Building Twizzler

Now that we've got the toolchain built , we can compile the rest of Twizzler. Run

```
cargo build-all
```

which will compile several "collections" of packages:
  1. The build tools, for things like making the initrd.
  2. The kernel.
  3. The userspace applications.

By default all will be built in release mode. Debug mode, which runs much slower but leaves
workspace crates unoptimized, is available with:

```
cargo build-all --profile debug
```

## Step 3: Running Twizzler

You can start Twizzler in Qemu by running

```
cargo start-qemu
```

which will bootup a qemu instance. If you want to run the debug mode version, you can run

```
cargo start-qemu --profile debug
```


To pass a host PCI device through to the guest, bind it to `vfio-pci` on the host and run

```
cargo start-qemu --passthrough gpu
```

which finds the single vfio-pci bound display-class device. To name a device, give its PCI address,
e.g. `--passthrough 0a:00.0`. This adds `-device vfio-pci,host=<address>` to the QEMU command line, and
requires an x86_64 guest running under KVM.

When running from command line, if you don't have access to a screen, QEMU may require you add `-q=-nographic` to the command.


## Step 4: Exiting Twizzler

At the moment Twizzler does not have a shutdown command.  To exit the QEMU based simulation use the ```Ctrl-a X``` command which is a part of the simulator.
