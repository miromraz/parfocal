# Contributing

Code written with AI assistants is welcome. It has to meet the same rules as any other code,
and a person answers for it.

## AI assistance

- Say in the pull request which parts an assistant wrote. One sentence is enough.
- Whoever opens the pull request has read the change, can explain it and answers questions.
- Do not name an assistant as author, co-author, reviewer or tester, and do not add
  `Co-authored-by` or `Signed-off-by` lines for one.

## What a change needs

1. One purpose, and the reason for it in the commit message.
2. These commands without complaints:

       cargo fmt --all --check
       cargo clippy --workspace --all-targets -- -D warnings
       cargo test --workspace

3. A test that fails without the change, wherever that is possible without hardware.
4. For anything that a camera sees or does: the phone, the kernel version, the command and its
   output. "Compiled" and "tested on a phone" are different claims, so write which one it is.

## Rules that are easy to break

- No stand-ins. No faked ioctl results, no pictures from a generator that poses as a camera and
  no `todo!()`. If a value is unknown, make it a field of the tuning or profile file and
  write in the README that nobody has measured it.
- Give the source of register values and algorithms: a kernel file, a document, a measurement.
  Name the licence if you ported code. parfocal does not link to libcamera.
- Nothing that belongs to a manufacturer: no firmware, tuning files, `.tree` files or tables
  taken from them, also not in tests.
- No pictures of people or homes. Numbers about a picture are enough in most cases.
- Move a focus motor only inside the range from its calibration. Beyond it, the lens can hit
  its stop.
- Few comments: only what the code cannot say, such as hardware quirks, units, safety and where
  a value comes from.
- New dependencies need a reason. The kernel and Vulkan interfaces are used directly.
