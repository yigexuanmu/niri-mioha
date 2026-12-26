### Agent Seat

<sup>Since: next release</sup>

`niri msg agent` lets a program drive apps: capture a window, click, scroll, press keys and type.
It's meant for AI agents, and works just as well for scripts and UI tests.

By default, the input comes from a second seat, with its own pointer, keyboard focus and clipboard.
So a program can work in one window while you work in another, and it doesn't matter whether its window is on screen.
A small cursor on the window shows where the agent is.

```sh
# Open an app for the agent, and print the id of its window.
niri msg agent launch -- gnome-calculator

# Look at it, click a point of that image, and type.
niri msg agent capture --id 7 --path /tmp/calc.png
niri msg agent click --id 7 --image /tmp/calc.png 200 340
niri msg agent type --id 7 "12*34"
niri msg agent key --id 7 Return
```

Points are in logical pixels from the top-left corner of the window, or in pixels of a capture with `--image`.
See `niri msg agent --help` for all actions.

Every action waits until the window settles, then prints a receipt in JSON: which areas changed, which popups and windows opened or closed, and where the keyboard focus is.
With `--require-change`, an action that changed nothing exits with code 3, which stops a chain of commands at a click that missed.

### Which windows it can use

Apps started with `niri msg agent launch` always work.
They see only the agent's seat, they never take your focus, and you can match their windows with the [`is-agent`](./Configuration:-Window-Rules.md#is-agent) window rule.
Focus one of them, for example by clicking into it, and it's yours until you focus something else: the agent's input is refused in the meantime.
This is handy for steps that you'd rather do yourself, like logging in.

An app that hands over to an instance that's already running, like most browsers, opens its window there instead.
Give it a separate profile.

Of the windows that you opened yourself, the agent seat can use those of apps that handle several seats, like GTK and Qt apps, Firefox and Alacritty.
Apps that handle only one, like Chromium, Electron apps and kitty, and all X11 apps need your own mouse and keyboard.

### Using your own mouse and keyboard

With `--user`, an action goes through your own mouse and keyboard, which works with every app:

```sh
niri msg agent click --user --id 12 300 200
niri msg agent key --user super+d
```

niri focuses the window, which brings it into view, and moves your cursor to the point.
Keys can trigger your binds.
With `--output` instead of `--id`, actions reach everything that's on a screen, like panels and launchers.

You always come first:

- An action waits until you haven't used the mouse and keyboard for a second. It gives up after five seconds.
- As soon as you use them again, it stops, and lets go of the keys and buttons that it held.
- If something else covers the point, the action is refused rather than clicking on that.
- It doesn't work while the session is locked.

### Games and other X11 apps

X11 apps, including Wine and Proton games, work with `launch`, given that [xwayland-satellite](./Xwayland.md) is installed.
They get an Xwayland of their own, because an X server has only one pointer and one focus.

```sh
niri msg agent launch --timeout 90 -- wine ~/Games/game.exe

niri msg agent key --id 9 --hold 1500 w              # Walk.
niri msg agent move-by --id 9 200 0                  # Turn the camera.
niri msg agent click --id 9 --hold 2000 400 300
```

Steam starts games by itself, so those need `--user`.

Windows that you can't see only draw about once a second, and many games run just as slowly then.
Use [`offscreen-fps`](./Configuration:-Window-Rules.md#offscreen-fps) to keep the agent's going:

```kdl
workspace "agent"

window-rule {
    match is-agent=true

    open-on-workspace "agent"
    offscreen-fps 30
}
```

> [!WARNING]
> Anti-cheat systems may take this for a cheat. Don't use it in online games that have one.

### Setting up an AI agent

`niri msg agent guide` explains how to use the commands together.
It's part of the niri binary, so it always matches the version you have installed.

An AI agent has to know that the command exists.
Either tell it to run `niri msg agent guide` first, or install the short skill in `resources/agent/skill` of the source tree, which does so and adds some rules, like asking before it uses your mouse and keyboard.
For Claude Code, link the directory to where it looks for skills:

```sh
ln -s ~/source/rs/niri/resources/agent/skill ~/.claude/skills/niri-agent
```

Two of the commands need Python 3.11 or newer:

- `niri msg agent ui --id 7` lists the controls of a window and where to click them, from its accessibility tree.
  It needs PyGObject and AT-SPI (`python-gobject` and `at-spi2-core` on Arch).
- `niri msg agent firefox https://example.com` launches a separate Firefox on the agent seat, with a copy of your current logins.
  It needs rsync.

### Security

Any program that can reach niri's IPC socket can use these actions.
That doesn't let it do more than it could before, see [Security Model](./Security-Model.md).
To turn them off, use `off` in the [`agent`](./Configuration:-Miscellaneous.md#agent) section of the config.
