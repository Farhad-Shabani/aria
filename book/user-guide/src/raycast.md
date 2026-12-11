{{#title Start Aria dictation from Raycast - Aria User Guide}}

# Raycast

Start dictation or an ask from Raycast. The commands are scripts in the Aria
repository. Clone it once and keep the folder:

```sh
git clone https://github.com/Farhad-Shabani/aria.git ~/aria
```

In Raycast's Script Commands settings, add `~/aria/integrations/raycast` as a
script folder. Then search Raycast for:

| Command | Does |
|---|---|
| **Aria Dictate** | Types as you speak, until you run it again |
| **Aria Dictate to Clipboard** | Copies the text once you pause |
| **Aria Ask** | Opens Terminal, records a request, and prints the reply |

**Aria Dictate** types as you speak where
[your settings](./macos.md#output-and-delivery) and speech model allow.
Otherwise it types the whole text when you stop. Click into a text field before
you open Raycast. Typing needs
[**Device Control and Data Access**](./permissions.md) (**Accessibility** before
macOS 27). **Aria Ask** needs an [assistant](./chat.md#before-you-start).

The scripts start Aria's background service if it isn't running. If a command is
missing from Raycast, check the script folder. If it runs but fails, run `aria
doctor`.

Next, see when Aria records in your [tmux](./tmux.md) status bar.
