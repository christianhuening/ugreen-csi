# Checking your NAS

`scripts/nas-check.sh` finds out whether your UGREEN NAS can do what this driver needs: serve a disk over the
network (NVMe over TCP) from a container. It is not the driver and stores nothing of yours.

Unofficial project. Not affiliated with, sponsored or endorsed by UGREEN.

**Nobody has run this on a real NAS yet, only on virtual machines.** The first step below changes nothing. The
second and third do. Have a backup before you go further than the first.

## You need

- A UGREEN NAS with an x86 processor, UGREEN's Docker app, and SSH switched on. Your account must be allowed to
  use `sudo`.
- For steps 2 and 3: a second Linux machine in the same network, with the package `nvme-cli` (Debian, Ubuntu:
  `sudo apt install nvme-cli`). `sudo modprobe nvme_tcp` has to work there. It does not with Raspberry Pi OS,
  whose kernel lacks this module. A virtual machine is fine, if it has an address of its own in your network.

In the examples the NAS has the address 192.0.2.10 and the second machine 192.0.2.11. Use your own.

Download the script to your computer, copy it to the NAS and log in:

```
curl --fail --remote-name https://raw.githubusercontent.com/christianhuening/ugreen-csi/main/scripts/nas-check.sh
scp nas-check.sh admin@192.0.2.10:
ssh admin@192.0.2.10
```

If your volume is not `/volume1`, add for example `--volume /volume2` to every command.

## Step 1: look, change nothing

```
sudo bash nas-check.sh 2>&1 | tee -i nas-check-1.txt
```

Every line starts with `PASS`, `WARN` or `FAIL`. With a `FAIL`, stop here and send us the output. `WARN` does not
stop the test.

## Step 2: export a throwaway disk

If you use the UGOS firewall, leave it switched on and do not add a rule for this test. Whether it lets the disk
through is one of the questions.

```
sudo bash nas-check.sh export --yes --client 192.0.2.11 2>&1 | tee -i nas-check-2.txt
```

Without `--yes` the script only says what it would do.

After a few seconds it prints commands for the second machine and waits. Copy them from there, because they are
different each time. They connect the disk and copy 64 MiB on it. If `dd` says that the disk does not exist, wait
a few seconds and repeat it.

Then change something in the UGOS firewall and change it back. The script looks every 5 seconds whether its
firewall table is still there, and puts it back. If UGOS removes the table, other machines can reach the port for
up to 5 seconds. Finally disconnect the second machine and press Enter on the NAS. The script removes everything
and shows the result.

## Step 3: restart the NAS during an export

This shows what a restart does to the container and to the disk. Do it only if step 2 had no `FAIL`.

**The disk keeps the NAS volume in use, so UGOS may not be able to unmount it cleanly.** In our virtual machines
the file system repaired itself from its journal at the next start, and nothing was lost. On a NAS this is
untested. If the restart also interrupts the RAID, UGOS may check or rebuild the whole array afterwards, which can
take many hours. Stop your other containers first, and do not do this step without a backup.

```
sudo bash nas-check.sh export --yes --keep --client 192.0.2.11 2>&1 | tee -i nas-check-3.txt
```

Run the printed commands on the second machine, stay connected, and press Enter on the NAS. This time everything
stays in place, and the script ends.

**Restart the NAS right away, because the port stays open until then.** The container goes on checking the firewall
table every 5 seconds. It puts the table back if something removes it, and closes the port if that fails. But it
can do this only while Docker runs. To see the table:

```
sudo docker exec ugreen-csi-nas-check nft list table inet ugreen_csi_nas_check
```

If you do not want to restart the NAS after all, run `sudo bash nas-check.sh cleanup`.

Restart the NAS in the UGOS interface. A few minutes later, log in again:

```
sudo bash nas-check.sh after-reboot 2>&1 | tee -i nas-check-4.txt
sudo journalctl --boot | grep -i recover | tee nas-check-5.txt
sudo bash nas-check.sh cleanup
```

On the second machine run the `nvme disconnect` line that `after-reboot` prints.

`after-reboot` also says whether the file system had to be recovered and whether the RAID is busy or incomplete. A
check that UGOS had planned anyway looks the same. `nas-check-3.txt` shows the state of the RAID before the restart.

## What each mode changes

| Mode | Changes on the NAS |
|---|---|
| `read-only` | Nothing. This is the default |
| `export` | Until it ends: see the list below |
| `export --keep` | The same, but it stays until you run `cleanup`. The container also starts again after a restart |
| `after-reboot` | Nothing |
| `cleanup` | Removes what `export` created |

`export` creates these things and touches nothing else:

- the directory `/volume1/ugreen-csi-nas-check` with a file of 1 GiB,
- the privileged container `ugreen-csi-nas-check`, and its image if you do not have it yet,
- the kernel modules `nvmet`, `nvmet_tcp` and those that they need, and `nf_tables` for the firewall table,
- the firewall table `ugreen_csi_nas_check`, which admits only the second machine to TCP port 4420,
- the export itself. Its names start with `nqn.2026-12.de.huenix.ugreen-csi:nas-check`, and it uses the number
  44200 in the kernel's list of ports.

The port opens only after the firewall table is in place. The connection has no password and no encryption, and
the file holds only random data.

**The container** uses the image of [flannel](https://github.com/flannel-io/flannel), a network add-on for
Kubernetes, but only the small tools in it (`sh`, `modprobe`, `mount`, `nft`). flannel itself does not run. We
took a public image because the NAS may lack `nft`, and because the driver will also bring its own tools. The
script names the image by its checksum, so you get exactly the one that we tested. The download is about 37 MB.

## How to undo it

`export` removes everything when it ends, also after Ctrl-C or when the SSH connection breaks. After a broken
connection you do not see the result, so run this once to be sure. It is also the way to remove what is left for
any other reason:

```
sudo bash nas-check.sh cleanup
```

If you ran `export` with `--volume`, use the same here, for example:

```
sudo bash nas-check.sh cleanup --volume /volume2
```

You can repeat this as often as you like. With the wrong volume it changes nothing and prints the right command. The
volume has to be mounted. Do not delete the directory by hand before that, because the script keeps its notes
there. If `cleanup` cannot remove the export, restart the NAS and run it again. A restart removes everything except
the container, its image and the directory.

Some things can stay, and `cleanup` names them:

- Kernel modules that something else uses by then stay loaded until the next restart. They do no harm. On many
  systems this includes `configfs`, because the system itself mounts it as soon as the module is there.
- `nf_tables` always stays loaded until the next restart, if it was not loaded before. Unloading it could remove
  the firewall tables of others.
- An image that another container uses by then. `cleanup` removes it later, if you run it again.

## What to send back

1. The files `nas-check-1.txt` to `nas-check-5.txt`, as far as you got.
2. The model of the NAS and the UGOS version from the UGOS interface.
3. Was the UGOS firewall switched on in step 2, and what did you change in it?
4. What the second machine printed, if a command failed there.
5. Step 3: how long did the restart take, and did UGOS report anything unusual afterwards?

**Before you post this publicly, remove:**

- the IP addresses of your machines,
- user and host names, for example in the shell prompt and in `nas-check-5.txt`,
- names after "something else already uses the NVMe target", and names of firewall tables that you do not want
  to show.

The long random numbers in the printed commands belong only to the test and can stay.
