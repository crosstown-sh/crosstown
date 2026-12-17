# Install Crosstown

On a Mac, install the app with Homebrew:

~~~sh
brew install --cask crosstown-sh/tap/crosstown
~~~

On Linux, or on a Mac without Homebrew, run the install script. It needs no sudo:

~~~sh
curl -fsSL https://crosstown.sh/install | sh
~~~

Or download the app for [Apple silicon Mac](https://github.com/crosstown-sh/crosstown/releases/latest/download/Crosstown-macOS-arm64.zip), [Intel Mac](https://github.com/crosstown-sh/crosstown/releases/latest/download/Crosstown-macOS-x64.zip), [Linux x86-64](https://github.com/crosstown-sh/crosstown/releases/latest/download/Crosstown-linux-x64.tar.gz) or [Linux ARM64](https://github.com/crosstown-sh/crosstown/releases/latest/download/Crosstown-linux-arm64.tar.gz).

Every way you get a tray menu, a local dashboard, `xt` and `xtd`, plus SSH workers for Linux on ARM64 and x86-64. Everything in this walkthrough runs on your computer. You don’t need a cloud account or a paid runner.

The script checks the download against the release’s signed checksums before it installs anything. It installs into `~/.local/share/crosstown`, links `~/.local/bin/xt` and prints the next command. It leaves your shell profile and any other installation alone. You can [read it first](https://crosstown.sh/install). The sections below also cover installing a download by hand.

## Get the Mac app

Homebrew puts **Crosstown** in **Applications** and links `xt`. The install script puts the app in `~/.local/share/crosstown/current` and prints the command that opens it. Either way, macOS identifies the developer as **TINY TIGER STUDIO LIMITED**.

1. Open **Crosstown** and look for the traffic light in the menu bar.
2. Choose **Connections**. If you have no targets yet, select **This computer**, name it `here` and set **Concurrent slots** to `2`. Choose **automatic** under **Placement** to let unnamed runs use this computer. Choose **Preview**, check the two slots and select **Save connection**.
3. Choose **Open workspace** in the menu bar to see your queue and run history.

To install by hand, download [`Crosstown-macOS-arm64.zip`](https://github.com/crosstown-sh/crosstown/releases/latest/download/Crosstown-macOS-arm64.zip) for Apple silicon or [`Crosstown-macOS-x64.zip`](https://github.com/crosstown-sh/crosstown/releases/latest/download/Crosstown-macOS-x64.zip) for an Intel Mac. Check it against [`SHA256SUMS`](https://github.com/crosstown-sh/crosstown/releases/latest/download/SHA256SUMS) as described for Linux below. Unzip it, move **Crosstown.app** to **Applications** and open it. Keep any existing installation until its jobs finish. If macOS blocks the app, keep its protections enabled and check where the download came from.

## Get the Linux app

The install script picks the archive for your computer. To install by hand, run `uname -m`. Download [`Crosstown-linux-x64.tar.gz`](https://github.com/crosstown-sh/crosstown/releases/latest/download/Crosstown-linux-x64.tar.gz) for `x86_64` or [`Crosstown-linux-arm64.tar.gz`](https://github.com/crosstown-sh/crosstown/releases/latest/download/Crosstown-linux-arm64.tar.gz) for `aarch64`, with [`SHA256SUMS`](https://github.com/crosstown-sh/crosstown/releases/latest/download/SHA256SUMS) and [`SHA256SUMS.sshsig`](https://github.com/crosstown-sh/crosstown/releases/latest/download/SHA256SUMS.sshsig). Check the signature with the key from the install script’s `release_ssh_key` line, then the archive:

~~~sh
key=$(curl -fsSL https://crosstown.sh/install | sed -n "s/^release_ssh_key='\(.*\)'$/\1/p")
printf 'release@crosstown.sh namespaces="crosstown-release" %s\n' "$key" > allowed_signers
ssh-keygen -Y verify -f allowed_signers -I release@crosstown.sh -n crosstown-release -s SHA256SUMS.sshsig < SHA256SUMS
sha256sum -c --ignore-missing SHA256SUMS
~~~

Extract the archive into a fresh directory. Keep the entire **Crosstown** folder together. In a fresh Bash terminal, enter that folder and run the following. Stop if a checksum fails.

~~~sh
sha256sum -c SHA256SUMS && export PATH="$PWD/bin:$PATH" && xt --version
~~~

Install Bash for local commands and Git for project builds. On a desktop, run `xt-tray` and choose **Connections**. The install script prints where its `xt-tray` is. For a browser-only setup, run `xt ui --connections`. If you have no targets, choose **This computer** as above or run `xt connect local --name here --set slots=2 --set placement=automatic` in your terminal. Run `xt targets` to check the saved connection. Keep the printed link private and press Ctrl-C when finished.

## Use xt in future terminals

Homebrew links `xt` into its own `bin` directory, and the install script links `~/.local/bin/xt`. For an app you installed by hand, move it to its permanent location and choose **Terminal link → Link xt in ~/.local/bin**. This creates a shortcut to this copy of `xt`. It leaves existing files and shell profiles alone.

Open a fresh terminal and run `command -v xt`. Check that it points where you expect. If `~/.local/bin` is missing from your PATH, you can add `export PATH="$HOME/.local/bin:$PATH"` to your shell profile. Check for another installation first, since the first match on PATH wins.

To remove the shortcut before moving or deleting the app, choose **Terminal link → Remove this xt link**. You can also run `xt-tray --link-xt` or `xt-tray --unlink-xt` from a terminal set up as above.

## Update Crosstown

With Homebrew, run `brew upgrade --cask crosstown`. Quit the app first.

An install from the script is a managed installation with an **Updates** menu. Choose **Updates → Check for updates** in the tray. Review the version and build number before choosing **Install**. New commands use the updated tools. Running jobs keep their original programs. Quit and reopen the app through `~/.local/share/crosstown/current` to update the menu. If the build changes during review, check again. Without a desktop, run `xt update check --root ~/.local/share/crosstown`, then `xt update apply` with the same root.

For an app you installed by hand, keep the old copy until its jobs finish. Check the new download’s checksum, quit the tray and replace the app in the same location. If changing locations, remove any terminal link from the old copy first and link the new copy afterwards.

## Keep the queue ready

Starting at login is optional. Once the app and your configuration are in their permanent locations, choose **Local queue at login…** in the menu bar. Check the worker path and service definition, then choose **Start at login**. You can return here to remove the service when the queue is idle. Your settings and history stay on this computer.

## Run a command

Try this from any directory. The first command runs without copying a project. Replace `here` if you used a different target name.

~~~sh
xt run -t here --no-source -- 'echo "hello from slot $XT_SLOT"'
xt ps --all
~~~

Look for the greeting and a run ID. From a project directory you can use `xt run -t here -- cargo test` or your usual test command.

## Watch the output

Select the run in **Open workspace** to see its output. Keep the private browser link on your computer. You can also [search previous output](/docs/logs/) from your terminal. Try [shell interception](/docs/shims/) when you want ordinary build commands to join the queue.

## Remove Crosstown

Let running jobs finish first. Removing Crosstown leaves your settings and run history in place until you delete them in the last step.

If you installed with the script, run it again with `--uninstall`. It stops the queue it started, removes its login service and terminal link, switches off its shims and deletes `~/.local/share/crosstown`. It leaves anything another installation made.

~~~sh
curl -fsSL https://crosstown.sh/install | sh -s -- --uninstall
~~~

If you installed with Homebrew or by hand, turn off what you set up from the app, then remove it:

1. Choose **Terminal link → Remove this xt link** if you made one, or run `xt-tray --unlink-xt` from the app.
2. Choose **Local queue at login…** and remove the service, or run `xt setup xtd --uninstall`.
3. Run `xt shims off` if you set up shims.
4. Quit Crosstown. Run `brew uninstall --cask crosstown`, or move the app or extracted folder to the Trash.

Either way, delete the shim directory from PATH in your shell profile if you added it.

Deleting settings and history is a separate, deliberate step. It removes `~/.config/crosstown` and `~/.local/state/crosstown`, including your targets, run logs and shims. After the script, run it once more with `--purge`. With Homebrew, use `brew uninstall --zap --cask crosstown` in step 4 instead. After a manual install, delete those two folders yourself.

~~~sh
curl -fsSL https://crosstown.sh/install | sh -s -- --uninstall --purge
~~~

Device keys and sign-ins stay in your keychain or secret service under `crosstown.identity.v1` and `crosstown`. Delete them there if you no longer need them.
