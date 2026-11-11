# Omarchy integration

Nothing here is installed automatically. Once `encore` is on `PATH`:

```
omarchy hook install post-boot omarchy/post-boot-restore.sh
```

That restores the `last` layout at login and starts `encore watch`. To skip
restore once (for example after a bad crash), run:

```
touch ~/.local/state/encore/skip-restore
```

Keybinding example for `~/.config/hypr/bindings.lua`:

```lua
o.bind("SUPER + SHIFT + S", "Save session", "encore save")
o.bind("SUPER + SHIFT + E", "Session manager", { launch = "encore-ui" })
```
