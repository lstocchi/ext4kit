# Mastering ext4kit: a hands-on guide

ext4kit writes real ext4 disk images from scratch, without Linux, `mke2fs` or
a loop mount, so a Windows or macOS host can produce a disk a Linux VM mounts.
This guide works through it with short labs: build an image, look inside it
with e2fsprogs, change it, and track a git checkout through it.

Every lab has two tabs. **Windows** builds in PowerShell and verifies in WSL.
**Linux / macOS** does both in one terminal. Pick your tab once and the rest of
the page follows.

> ext4kit is judged by `e2fsck`, not by whether a command printed an error.
> Run the verify step after every lab: a broken image often mounts fine and
> corrupts data later.

## 0. Setup

<!-- tabs:start -->

#### **Windows**

You need two environments:

| Side | Runs | Job |
|------|------|-----|
| Windows, PowerShell | `ext4kit create / edit / snapshot` | builds and changes the `.img` |
| WSL (any distro with e2fsprogs) | `scripts/verify-image.sh`, `e2fsck`, `debugfs` | checks the image |

1. Install Rust from <https://rustup.rs> and [git](https://git-scm.com/download/win).
2. Install a WSL distro and e2fsprogs inside it:
   ```powershell
   wsl --install -d Ubuntu
   wsl -d Ubuntu -- sudo apt-get install -y e2fsprogs
   ```
3. Clone, then build and install the CLI. The repository pins its Rust
   version in `rust-toolchain.toml`, so rustup fetches the right one:
   ```powershell
   git clone https://github.com/redhat-developer/ext4kit.git
   cd ext4kit
   cargo install --locked --path crates/ext4kit-cli
   ext4kit --help
   ```
4. Create a lab folder that both sides can see. `C:\tmp` on Windows is
   `/mnt/c/tmp` in WSL:
   ```powershell
   $Lab = "C:\tmp\ext4kit-lab"
   New-Item -ItemType Directory -Force $Lab | Out-Null
   ```
5. Open a **second** terminal for verifying. Run `wsl -d Ubuntu` from the
   repository folder and you land in the same folder on the Linux side:
   ```bash
   LAB=/mnt/c/tmp/ext4kit-lab
   bash scripts/verify-image.sh   # no arguments: prints usage
   ```

Use PowerShell (or `cmd`) for ext4kit itself, not Git Bash. Git Bash rewrites
arguments that look like POSIX paths, so `--add /x:/opt` arrives mangled.

If `verify-image.sh` fails with `set: pipefail: invalid option`, git checked
the script out with CRLF line endings. Run
`git config core.autocrlf input` and check the file out again.

#### **Linux / macOS**

Everything happens in one terminal: ext4kit builds the image and e2fsprogs
checks it on the same machine.

1. Install the build tools, git and e2fsprogs:
   ```bash
   # Debian / Ubuntu
   sudo apt-get install -y build-essential pkg-config libssl-dev git e2fsprogs
   # Fedora
   sudo dnf install -y gcc pkgconf-pkg-config openssl-devel git e2fsprogs
   # macOS on Apple Silicon (Homebrew); e2fsprogs is keg-only, so put its sbin on PATH
   xcode-select --install
   brew install e2fsprogs
   export PATH="$(brew --prefix e2fsprogs)/sbin:$PATH"
   ```
2. Install Rust from <https://rustup.rs>.
3. Clone, then build and install the CLI. The repository pins its Rust
   version in `rust-toolchain.toml`, so rustup fetches the right one:
   ```bash
   git clone https://github.com/redhat-developer/ext4kit.git
   cd ext4kit
   cargo install --locked --path crates/ext4kit-cli
   ext4kit --help
   ```
4. Create a lab folder:
   ```bash
   LAB=/tmp/ext4kit-lab
   mkdir -p "$LAB"
   ```

`e2fsck` and `debugfs` usually live in `/usr/sbin` (or `/sbin`). If your shell
cannot find them as a normal user, add that directory to `PATH`.

<!-- tabs:end -->

Run every command from the repository root, because the verify step calls
`scripts/verify-image.sh`. After `git pull`, run the `cargo install` line again
to pick up the new CLI.

---

## 1. The rule to learn first: `--add` keeps the source's name

`--add SRC:/DEST` creates `DEST/<basename of SRC>`. It does **not** pour the
contents of `SRC` straight into `DEST`.

| Host source | `--add` | Path in the image |
|-------------|---------|-------------------|
| directory `src` holding `hello.txt` | `src:/opt` | `/opt/src/hello.txt` |
| directory `src` | `src:/` or just `src` | `/src/hello.txt` |
| file `src/hello.txt` | `src/hello.txt:/opt` | `/opt/hello.txt` |
| git checkout `repo` | `repo:/opt` | `/opt/repo/...` |

To put one file directly under `DEST`, add the file. Missing destination
directories are created for you.

---

## 2. The CLI at a glance

```text
ext4kit create   --add SRC[:/DEST]... [--from IMAGE] [--size MIB] [--chown UID[:GID]]
                 [--root-owner UID[:GID]] [--track [--label NAME]] OUTPUT.IMG
ext4kit edit     IMAGE.IMG <rm|mkdir|chmod|chown|add|write|cat|test|ln> ...
ext4kit snapshot [--dry-run] [--allow-unstable] [--ignore-uuid] IMAGE.IMG
```

`ext4kit <command> --help` lists every flag. The verifier:

```bash
bash scripts/verify-image.sh IMAGE ['debugfs request' ...]
```

It runs `e2fsck -fn` (full check, read-only), then each extra argument as a
`debugfs -R` request, and exits non-zero if `e2fsck` found anything.

| debugfs request | Shows |
|-----------------|-------|
| `ls -l /dir` | entries, modes, owners, sizes |
| `stat /path` | inode: type, mode, owner, size, link count, extents |
| `cat /path` | file contents |
| `ea_list /path` | extended attributes |
| `htree /dir` | hashed directory index |
| `stats` | superblock, features, free counts |

---

## 3. Creating images

### Lab 3.1: a directory keeps its name

<!-- tabs:start -->

#### **Windows**

```powershell
$Lab = "C:\tmp\ext4kit-lab"
Remove-Item -Recurse -Force $Lab -ErrorAction Ignore
New-Item -ItemType Directory -Force $Lab\src\sub | Out-Null
"Created by ext4kit" | Set-Content $Lab\src\hello.txt
"nested" | Set-Content $Lab\src\sub\a.txt
ext4kit create --add $Lab\src:/opt $Lab\out.img
```

Verify (WSL):

```bash
LAB=/mnt/c/tmp/ext4kit-lab
bash scripts/verify-image.sh $LAB/out.img 'ls -l /opt' 'ls -l /opt/src' 'cat /opt/src/hello.txt'
```

#### **Linux / macOS**

```bash
LAB=/tmp/ext4kit-lab
rm -rf "$LAB" && mkdir -p "$LAB/src/sub"
echo "Created by ext4kit" > "$LAB/src/hello.txt"
echo "nested" > "$LAB/src/sub/a.txt"
ext4kit create --add "$LAB/src:/opt" "$LAB/out.img"
bash scripts/verify-image.sh "$LAB/out.img" 'ls -l /opt' 'ls -l /opt/src' 'cat /opt/src/hello.txt'
```

<!-- tabs:end -->

Expect `/opt/src`, not `/opt/hello.txt`. Try `'stat /opt/hello.txt'`: debugfs
answers `File not found`.

Now add the **file** instead:

<!-- tabs:start -->

#### **Windows**

```powershell
ext4kit create --add $Lab\src\hello.txt:/opt $Lab\file.img
```

```bash
bash scripts/verify-image.sh $LAB/file.img 'ls -l /opt' 'cat /opt/hello.txt'
```

#### **Linux / macOS**

```bash
ext4kit create --add "$LAB/src/hello.txt:/opt" "$LAB/file.img"
bash scripts/verify-image.sh "$LAB/file.img" 'ls -l /opt' 'cat /opt/hello.txt'
```

<!-- tabs:end -->

### Lab 3.2: compose an image from several sources

Repeat `--add`. Sources land side by side, and a destination directory that
already exists is merged into.

<!-- tabs:start -->

#### **Windows**

```powershell
New-Item -ItemType Directory -Force $Lab\etc, $Lab\bin | Out-Null
"127.0.0.1 localhost" | Set-Content $Lab\etc\hosts
"tool" | Set-Content $Lab\bin\tool
ext4kit create --add $Lab\etc\hosts:/etc --add $Lab\bin:/opt --add $Lab\src:/opt $Lab\composed.img
```

```bash
bash scripts/verify-image.sh $LAB/composed.img 'ls -l /etc' 'ls -l /opt'
```

#### **Linux / macOS**

```bash
mkdir -p "$LAB/etc" "$LAB/bin"
echo "127.0.0.1 localhost" > "$LAB/etc/hosts"
printf '#!/bin/sh\necho hi\n' > "$LAB/bin/tool" && chmod 755 "$LAB/bin/tool"
ext4kit create --add "$LAB/etc/hosts:/etc" --add "$LAB/bin:/opt" --add "$LAB/src:/opt" "$LAB/composed.img"
bash scripts/verify-image.sh "$LAB/composed.img" 'ls -l /etc' 'ls -l /opt' 'stat /opt/bin/tool'
```

`/opt/bin/tool` keeps mode `0755`: on Unix hosts the file mode comes from the
host.

<!-- tabs:end -->

Expect `/etc/hosts`, `/opt/bin/tool` and `/opt/src/...`.

### Lab 3.3: sizing

Without `--size`, ext4kit scans the sources first and sizes the image for the
data, the ext4 metadata and some free space. With `--size MIB` it skips the
scan and imports in one streaming pass; the minimum is 16 MiB. Images are
sparse, so a large `--size` costs little real disk space.

<!-- tabs:start -->

#### **Windows**

```powershell
New-Item -ItemType Directory -Force $Lab\data | Out-Null
$bytes = New-Object byte[] (10MB); (New-Object Random).NextBytes($bytes)
[IO.File]::WriteAllBytes("$Lab\data\big.bin", $bytes)
ext4kit create --add $Lab\data:/srv $Lab\auto.img
ext4kit create --size 64 --add $Lab\data:/srv $Lab\fixed.img
Get-Item $Lab\auto.img, $Lab\fixed.img | Select-Object Name, Length
```

```bash
bash scripts/verify-image.sh $LAB/fixed.img 'stat /srv/data/big.bin' 'stats'
```

#### **Linux / macOS**

```bash
mkdir -p "$LAB/data"
head -c 10485760 /dev/urandom > "$LAB/data/big.bin"
ext4kit create --add "$LAB/data:/srv" "$LAB/auto.img"
ext4kit create --size 64 --add "$LAB/data:/srv" "$LAB/fixed.img"
ls -lhs "$LAB/auto.img" "$LAB/fixed.img"   # apparent size vs. allocated blocks
bash scripts/verify-image.sh "$LAB/fixed.img" 'stat /srv/data/big.bin' 'stats'
```

<!-- tabs:end -->

In `stat`, look at `EXTENTS:`; in `stats`, look at `Block count` and
`Free blocks`. Then try `--size 1`.

### Lab 3.4: ownership

`--chown` gives everything imported with `--add`, plus the destination
directories created for it, to one owner, like a Dockerfile `COPY --chown`.
`--root-owner` sets the owner of `/`. Files from an OCI base image (`--from`)
keep their own owners.

<!-- tabs:start -->

#### **Windows**

Windows files have no POSIX owner, so without `--chown` everything is
`root:root`.

```powershell
New-Item -ItemType Directory -Force $Lab\app | Out-Null
"print('hi')" | Set-Content $Lab\app\main.py
ext4kit create --add $Lab\app:/home/dev $Lab\root-owned.img
ext4kit create --chown 1000:1000 --root-owner 1000:1000 --add $Lab\app:/home/dev $Lab\owned.img
```

```bash
bash scripts/verify-image.sh $LAB/root-owned.img 'stat /home/dev/app/main.py'
bash scripts/verify-image.sh $LAB/owned.img 'ls -l /home' 'stat /home/dev/app/main.py' 'stat /'
```

#### **Linux / macOS**

On a Unix host, ext4kit keeps the host UID and GID, so without `--chown` the
files belong to you (`id -u`). The group is the file's own group, which is not
always `id -g`: on macOS a new file takes the group of its directory, so files
under `/tmp` are group `0` (`wheel`).

```bash
mkdir -p "$LAB/app"
echo "print('hi')" > "$LAB/app/main.py"
ext4kit create --add "$LAB/app:/home/dev" "$LAB/host-owned.img"
ext4kit create --chown 1000:1000 --root-owner 1000:1000 --add "$LAB/app:/home/dev" "$LAB/owned.img"
id -u; id -g
bash scripts/verify-image.sh "$LAB/host-owned.img" 'stat /home/dev/app/main.py'
bash scripts/verify-image.sh "$LAB/owned.img" 'ls -l /home' 'stat /home/dev/app/main.py' 'stat /'
```

<!-- tabs:end -->

Compare the `User:` and `Group:` lines in each `stat`.

### Lab 3.5: start from a container image (`--from`)

`--from` uses an OCI image as the base filesystem. A bare reference is looked
up in a local Podman or Docker engine first, then pulled from its registry.
`docker://` skips the local engine; `docker-daemon:` and
`containers-storage:` require the local Docker or Podman engine. Only
linux/amd64 and anonymous registry access are supported.

<!-- tabs:start -->

#### **Windows**

```powershell
New-Item -ItemType Directory -Force $Lab\myapp | Out-Null
"hello" | Set-Content $Lab\myapp\msg.txt
ext4kit create --from docker://docker.io/library/alpine:3.20 --add $Lab\myapp:/opt --chown 1000:1000 $Lab\alpine.img
```

```bash
bash scripts/verify-image.sh $LAB/alpine.img 'ls -l /opt/myapp' 'stat /bin/busybox' 'cat /etc/alpine-release'
```

#### **Linux / macOS**

```bash
mkdir -p "$LAB/myapp"
echo "hello" > "$LAB/myapp/msg.txt"
ext4kit create --from docker://docker.io/library/alpine:3.20 --add "$LAB/myapp:/opt" --chown 1000:1000 "$LAB/alpine.img"
bash scripts/verify-image.sh "$LAB/alpine.img" 'ls -l /opt/myapp' 'stat /bin/busybox' 'cat /etc/alpine-release'
```

<!-- tabs:end -->

`/opt/myapp/msg.txt` is `1000:1000`; `/bin/busybox` stays `root:root`
because `--chown` never applies to `--from` content. With Docker or Podman
running, pull `alpine:3.20` and repeat with `--from docker-daemon:alpine:3.20`
or `--from containers-storage:docker.io/library/alpine:3.20`.

### Lab 3.6: a big directory gets an htree index

A directory that outgrows one block gets a hashed index (htree), as on a
mke2fs-created filesystem. Make a few thousand files:

<!-- tabs:start -->

#### **Windows**

```powershell
New-Item -ItemType Directory -Force $Lab\many\files | Out-Null
1..5000 | ForEach-Object { [IO.File]::WriteAllText("$Lab\many\files\f$_.txt", "$_") }
ext4kit create --add $Lab\many\files:/srv $Lab\many.img
```

```bash
bash scripts/verify-image.sh $LAB/many.img 'htree /srv/files' 'cat /srv/files/f4242.txt' | head -40
```

#### **Linux / macOS**

```bash
mkdir -p "$LAB/many/files"
for i in $(seq 5000); do echo "$i" > "$LAB/many/files/f$i.txt"; done
ext4kit create --add "$LAB/many/files:/srv" "$LAB/many.img"
bash scripts/verify-image.sh "$LAB/many.img" 'htree /srv/files' 'cat /srv/files/f4242.txt' | head -40
```

<!-- tabs:end -->

`htree` prints `Directory block does not have space for checksum` on every
indexed directory. That is expected: mke2fs images without `metadata_csum`
print the same line. The hash seed is random per image, so the layout
changes from run to run. Never compare two images byte for byte.

---

## 4. Editing an existing image

`ext4kit edit` changes an image that ext4kit created, with coreutils
semantics. The image keeps its size, and paths are absolute inside the image.
Each call is one operation.

**Setup:**

<!-- tabs:start -->

#### **Windows**

```powershell
$Lab = "C:\tmp\ext4kit-lab"
Remove-Item -Recurse -Force $Lab -ErrorAction Ignore
New-Item -ItemType Directory -Force $Lab\src\tree | Out-Null
"keep" | Set-Content $Lab\src\keep.txt
"drop" | Set-Content $Lab\src\drop.txt
"x" | Set-Content $Lab\src\tree\a.txt
ext4kit create --add $Lab\src:/data $Lab\out.img
```

#### **Linux / macOS**

```bash
LAB=/tmp/ext4kit-lab
rm -rf "$LAB" && mkdir -p "$LAB/src/tree"
echo keep > "$LAB/src/keep.txt"
echo drop > "$LAB/src/drop.txt"
echo x > "$LAB/src/tree/a.txt"
ext4kit create --add "$LAB/src:/data" "$LAB/out.img"
```

<!-- tabs:end -->

**Edits:**

<!-- tabs:start -->

#### **Windows**

```powershell
$Img = "$Lab\out.img"

# remove
ext4kit edit $Img rm /data/src/drop.txt
ext4kit edit $Img rm -r /data/src/tree
ext4kit edit $Img rm -f /data/missing          # -f: a missing path is fine

# create directories, change modes and owners
ext4kit edit $Img mkdir -p -m 0750 --owner 1000:1000 /a/b/c
ext4kit edit $Img chmod 0600 /data/src/keep.txt
ext4kit edit $Img chown -R 1000:1000 /data/src

# add keeps the basename, like create --add
"new" | Set-Content $Lab\new.txt
ext4kit edit $Img add $Lab\new.txt:/data/src

# write replaces (or creates) one file from a host file
"modified" | Set-Content $Lab\v2.txt
ext4kit edit $Img write $Lab\v2.txt /data/src/keep.txt
ext4kit edit $Img cat /data/src/keep.txt

# links
ext4kit edit $Img ln -s keep.txt /data/src/link.txt
ext4kit edit $Img ln /data/src/keep.txt /data/src/hard.txt

# test answers with its exit code only
ext4kit edit $Img test -L /data/src/link.txt; $LASTEXITCODE   # 0
ext4kit edit $Img test -e /data/src/drop.txt; $LASTEXITCODE   # 1
```

```bash
bash scripts/verify-image.sh $LAB/out.img 'ls -l /data/src' 'stat /data/src/hard.txt' 'stat /data/src/link.txt' 'ls -l /a/b'
```

#### **Linux / macOS**

```bash
IMG="$LAB/out.img"

# remove
ext4kit edit "$IMG" rm /data/src/drop.txt
ext4kit edit "$IMG" rm -r /data/src/tree
ext4kit edit "$IMG" rm -f /data/missing        # -f: a missing path is fine

# create directories, change modes and owners
ext4kit edit "$IMG" mkdir -p -m 0750 --owner 1000:1000 /a/b/c
ext4kit edit "$IMG" chmod 0600 /data/src/keep.txt
ext4kit edit "$IMG" chown -R 1000:1000 /data/src

# add keeps the basename, like create --add
echo new > "$LAB/new.txt"
ext4kit edit "$IMG" add "$LAB/new.txt:/data/src"

# write replaces (or creates) one file; "-" reads stdin
echo modified | ext4kit edit "$IMG" write - /data/src/keep.txt
ext4kit edit "$IMG" cat /data/src/keep.txt

# links
ext4kit edit "$IMG" ln -s keep.txt /data/src/link.txt
ext4kit edit "$IMG" ln /data/src/keep.txt /data/src/hard.txt

# test answers with its exit code only
ext4kit edit "$IMG" test -L /data/src/link.txt; echo $?   # 0
ext4kit edit "$IMG" test -e /data/src/drop.txt; echo $?   # 1

bash scripts/verify-image.sh "$IMG" 'ls -l /data/src' 'stat /data/src/hard.txt' 'stat /data/src/link.txt' 'ls -l /a/b'
```

<!-- tabs:end -->

Check that `keep.txt` and `hard.txt` share one inode with `Links: 2`, that
`link.txt` is a symlink to `keep.txt`, and that `/a/b/c` has mode `0750` and
owner `1000`. [editing.md](editing.md) covers every edit action.

---

## 5. Tracked folders and snapshots

Give an image a git checkout, let an agent change it inside a VM, then turn
the image's state into git commits on the host that you can review and
cherry-pick. `create --track` records a baseline commit; each `snapshot`
records the image's current state as a new commit on top of it.

```text
host checkout ──create --track──> image ──> refs/ext4kit/<label>/base
                                     │
                          VM edits the files
                                     │
              host: ext4kit snapshot ──> refs/ext4kit/<label>/head
```

The refs live under `refs/ext4kit/`, so git never fetches or pushes them. The
label defaults to the image file name without its extension (`tracked` for
`tracked.img`); pass `--label` when several images share a name.

### Lab 5.1: baseline, change, snapshot

This lab edits the image offline with `ext4kit edit` in place of a VM. The
`-c` options on the commit make it work whatever your git identity and
signing settings are.

<!-- tabs:start -->

#### **Windows**

```powershell
$Lab = "C:\tmp\ext4kit-lab"
Remove-Item -Recurse -Force $Lab -ErrorAction Ignore
New-Item -ItemType Directory -Force $Lab\repo\src | Out-Null
git -C $Lab\repo init -q
"print('hi')" | Set-Content $Lab\repo\src\main.py
git -C $Lab\repo add .
git -C $Lab\repo -c user.name=lab -c user.email=lab@example.com -c commit.gpgsign=false commit -qm init

ext4kit create --track --add $Lab\repo:/work $Lab\tracked.img

"print('ho')" | Set-Content $Lab\main.py
ext4kit edit $Lab\tracked.img write $Lab\main.py /work/repo/src/main.py
"notes" | Set-Content $Lab\notes.txt
ext4kit edit $Lab\tracked.img add $Lab\notes.txt:/work/repo

ext4kit snapshot --dry-run $Lab\tracked.img
ext4kit snapshot $Lab\tracked.img
git -C $Lab\repo diff --stat refs/ext4kit/tracked/base refs/ext4kit/tracked/head
git -C $Lab\repo diff refs/ext4kit/tracked/base refs/ext4kit/tracked/head
```

```bash
bash scripts/verify-image.sh $LAB/tracked.img 'ls -l /work/repo' 'cat /work/repo/src/main.py'
```

#### **Linux / macOS**

```bash
LAB=/tmp/ext4kit-lab
rm -rf "$LAB" && mkdir -p "$LAB/repo/src"
git -C "$LAB/repo" init -q
echo "print('hi')" > "$LAB/repo/src/main.py"
git -C "$LAB/repo" add .
git -C "$LAB/repo" -c user.name=lab -c user.email=lab@example.com -c commit.gpgsign=false commit -qm init

ext4kit create --track --add "$LAB/repo:/work" "$LAB/tracked.img"

echo "print('ho')" | ext4kit edit "$LAB/tracked.img" write - /work/repo/src/main.py
echo notes > "$LAB/notes.txt"
ext4kit edit "$LAB/tracked.img" add "$LAB/notes.txt:/work/repo"

ext4kit snapshot --dry-run "$LAB/tracked.img"
ext4kit snapshot "$LAB/tracked.img"
git -C "$LAB/repo" diff --stat refs/ext4kit/tracked/base refs/ext4kit/tracked/head
git -C "$LAB/repo" diff refs/ext4kit/tracked/base refs/ext4kit/tracked/head

bash scripts/verify-image.sh "$LAB/tracked.img" 'ls -l /work/repo' 'cat /work/repo/src/main.py'
```

<!-- tabs:end -->

The diff shows `src/main.py` changed and `notes.txt` added, with paths
relative to the repository even though the image has them under
`/work/repo`. Run `snapshot` again without changes: it reports that nothing
changed and moves no ref. To bring the work into your branch:

```text
git cherry-pick refs/ext4kit/tracked/head
```

### Snapshotting a live VM

`snapshot` reads the image file while the VM runs. First freeze the
filesystem in the guest so the journal is flushed and the image is
consistent:

```bash
# guest
sudo fsfreeze --freeze /mnt
# host
ext4kit snapshot tracked.img
# guest
sudo fsfreeze --unfreeze /mnt
```

When the filesystem is not frozen, `snapshot` refuses with a reason (for
example a journal that still needs recovery, or files changing during the
read). `--allow-unstable` overrides the stability checks, and `--ignore-uuid`
accepts an image whose filesystem UUID no longer matches the one recorded
at create time. Re-running `create --track` over a tracked image takes a
final snapshot first and keeps the old chain under
`refs/ext4kit/<label>/previous/<timestamp>/`.
[tracked-folders.md](tracked-folders.md) covers the full model.

---

## 6. Break it on purpose

Each of these must fail with a clear error and leave the image valid. After
each attempt, run the verifier on any image the command touched.

| Try | Expect |
|-----|--------|
| `edit IMG rm /work/missing` (no `-f`) | `no such file or directory` |
| `edit IMG rm /work/repo` (a directory, no `-r`) | `is a directory` |
| `edit IMG mkdir /x/y/z` (no `-p`) | `no such directory: /x/y` |
| `edit IMG mkdir` with a 256-byte name | `no longer than 255 bytes` |
| `create --size 1 ...` | `an image must be at least 16 MiB` |
| an output path inside an `--add` source | refused before the source is read |
| `edit IMG add` a file larger than the free space | `not enough free space`, image unchanged |
| `edit` on an image made by `mkfs.ext4` | `unsupported ext4 layout` |

<!-- tabs:start -->

#### **Windows**

```powershell
$Img = "$Lab\tracked.img"
ext4kit edit $Img rm /work/missing; $LASTEXITCODE
ext4kit edit $Img rm /work/repo; $LASTEXITCODE
ext4kit edit $Img mkdir /x/y/z; $LASTEXITCODE
ext4kit edit $Img mkdir ("/" + "a" * 256); $LASTEXITCODE
ext4kit create --add $Lab\repo $Lab\repo\inside.img; $LASTEXITCODE
$bytes = New-Object byte[] (100MB); [IO.File]::WriteAllBytes("$Lab\huge.bin", $bytes)
ext4kit edit $Img add $Lab\huge.bin:/; $LASTEXITCODE
```

```bash
bash scripts/verify-image.sh $LAB/tracked.img
```

#### **Linux / macOS**

```bash
IMG="$LAB/tracked.img"
ext4kit edit "$IMG" rm /work/missing; echo $?
ext4kit edit "$IMG" rm /work/repo; echo $?
ext4kit edit "$IMG" mkdir /x/y/z; echo $?
ext4kit edit "$IMG" mkdir "/$(printf 'a%.0s' $(seq 256))"; echo $?
ext4kit create --add "$LAB/repo" "$LAB/repo/inside.img"; echo $?
head -c 104857600 /dev/zero > "$LAB/huge.bin"
ext4kit edit "$IMG" add "$LAB/huge.bin:/"; echo $?
bash scripts/verify-image.sh "$IMG"
```

Unix hosts can hold entries Windows rarely has. Only files, directories and
symlinks can be imported:

```bash
mkdir -p "$LAB/odd"
mkfifo "$LAB/odd/pipe"
ext4kit create --add "$LAB/odd" "$LAB/odd.img"; echo $?   # refused: unsupported host file type

# hard links on the host become independent files in the image
rm "$LAB/odd/pipe"
echo one > "$LAB/odd/a"; ln "$LAB/odd/a" "$LAB/odd/b"
ext4kit create --add "$LAB/odd" "$LAB/odd.img"
bash scripts/verify-image.sh "$LAB/odd.img" 'stat /odd/a' 'stat /odd/b'

# an image made by mkfs.ext4 is refused by edit
truncate -s 64M "$LAB/mkfs.img" && mkfs.ext4 -q -F "$LAB/mkfs.img"
ext4kit edit "$LAB/mkfs.img" mkdir /x; echo $?
```

<!-- tabs:end -->

---

## 7. Going further

- [supported-features.md](supported-features.md): what ext4kit writes and
  what it does not.
- [architecture.md](architecture.md): the two-pass and streaming import
  design.
- [library.md](library.md): embedding ext4kit as a Rust library.
- [The README](https://github.com/redhat-developer/ext4kit#readme): the full
  CLI reference.

To mount an image on Linux, attach it to a VM as a raw disk, or try it on the
host:

```bash
sudo mount -o loop out.img /mnt && ls -l /mnt && sudo umount /mnt
```
