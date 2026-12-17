gpui: Holding Enter or Space no longer clicks an element that takes focus
while the key is down. An auto-repeat of the held key armed the keyboard
click of the newly focused element, and the release clicked it. On X11,
auto-repeats aren't marked as held yet, so this case still clicks there.
