{{#title Show Aria's recording status in tmux - Aria User Guide}}

# tmux

Show a red circle in the tmux status bar while Aria records, and a yellow ring
while it finishes the text. The setup uses scripts in the Aria repository. Clone
it once and keep the folder:

```sh
git clone https://github.com/Farhad-Shabani/aria.git ~/aria
```

Add this line to `~/.tmux.conf`:

```tmux
source-file ~/aria/integrations/tmux/tmux.conf
```

Reload it from a tmux terminal:

```sh
tmux source-file ~/.tmux.conf
```

A watcher script feeds the status bar. The [Raycast](./raycast.md) scripts start
it for you. Without them, run it in another terminal, and leave it open:

```sh
~/aria/integrations/tmux/status.sh
```

You should see the circle the next time you dictate.

If the bar stays empty, check the watcher and `aria service status`. **Ctrl-C**
in the watcher's terminal stops the display, not dictation. If the service was
stopped for a while, start the watcher again.

Next, see what each permission allows in [Permissions](./permissions.md).
