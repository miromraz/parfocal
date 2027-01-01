# Control services

A program outside parfocal can decide exposure, white balance, focus and lens shading, and find
faces. On the
Galaxy A52 this is a wrapper around the libraries of the phone's Android camera, so that a
picture is exposed exactly as the manufacturer does it. parfocal contains nothing of these
libraries, and works without a service.

The profile of a phone names the sockets, see `[[module.service]]` in `data/platforms`. When a
socket is missing, or a service fails or takes longer than two seconds, parfocal logs one line
and uses its own control until the camera is opened again.

## Messages

The service listens on Unix stream sockets. The path selects the camera and the use, so a
message names neither. One connection is one session and has one client. All numbers are
little-endian and packed. Every message begins with four letters. `u32 status` is 0 in all good
answers. After any error the service closes the connection.

### Exposure and white balance

On connection the service sends `A3H3`, `u32 status`, `u32 delay` and a decision with what the
sensor should start with. In this first decision, bit 0 of `sequence` says that the service knows
`A3B1` and `A3Q2`.

`A3Q1` hands over the statistics of one frame:

| Type | Content |
|-|-|
| u32 | sequence number of the frame, counted from the start of the stream |
| u64 | time in microseconds, only for logs, 0 if unknown |
| u32 | exposure lines of this frame, 0 if unknown. The service only checks them. |
| u32 | analogue gain code of this frame |
| u32 | length of the statistics, 302216 |
| | the statistics: the driver's `QCIS` container with the blocks up to type 0x8004 |

The exposure and the white balance follow the zoom. Stock Android measures the light only in what is
shown, in the shape of the readout, and counts a touch and faces from the corner of this window. The
driver of the Galaxy A52 always measures the whole readout. So while the picture is zoomed, parfocal
makes the statistics of the window out of the driver's: the grids have as many cells as before, and
the histograms keep their sum but lose the pixels of the cells outside. For the service the window
is the readout. It needs to know nothing of the zoom, so this works with every service. Statistics for
`A3Q3`, see below, stay as the driver wrote them, because such a driver measures the window itself.

Frames may be left out. The answer is a decision, `A3R1`, 84 bytes:

| Type | Content |
|-|-|
| u32 | status |
| u32 | sequence number of the statistics |
| u32 | the first frame that should show the decision, `sequence + delay` |
| u32 | frame length in lines, with the blank ones |
| u32 | exposure lines |
| u32 | analogue gain, the code for the sensor driver |
| u32 | digital gain, the code for the sensor driver |
| u64 | exposure time in nanoseconds |
| f32 | gain of the sensor, analogue and digital together |
| f32 | gain that the image processor adds before the statistics |
| f32 | gain that it adds after them, on the way to a new exposure |
| 3 × f32 | white balance: red, green (1) and blue |
| u32 | colour temperature in kelvin |
| f32 | light index, high in the dark |
| f32 | exposure of the shadows relative to the highlights |
| u32 | 1 when the exposure has settled |
| f32 | the gain that noise filters should count with |

A service that knows `A3B1` also knows `A3Q2`, the same request for more. The answer is `A3R2`,
the same fields and then 3 × `u32`: how many cells of a grid of 16 by 16 are brighter than 120 of
255, their mean brightness, and bit 0 if both were measured. They are not while the exposure changes.

Bit 1 of the first `sequence` says that the service knows `A3P1`, too, see below. Bit 2 says that
the service knows `A3Q3`, too. This request has the statistics as the driver wrote them, with all
blocks and any length. The answer is `A3R3`: the fields of `A3R2`, then 9 × `f32`, the matrix from
white-balanced sensor colours to sRGB row by row, and 64 × `u32` and 64 × `i32`, the first tone
curve as the image processor of Titan 170 takes it: factors in 1/4096 for 64 fixed levels, and the
slopes between them. Both replace those of the tuning. The last 16 × `f32` are for programs that
make photos of the raw frames. parfocal hands them on unread. Zeros mean that the service has none
yet.

`A3C1` has no answer and holds for all later statistics: `f32` brightness correction in stops,
`u32` flags, 4 × `f32` left, top, width and height of the part that counts, as
fractions of the readout, for `A3Q1` and `A3Q2` of the window above. All zero means the whole picture.
parfocal sends it again when the window moves.

| Flags | Meaning |
|-|-|
| bit 0 | lock the exposure |
| bit 1 | leave the tones to another program |
| bits 2 and 3 | metering: 0 that of the mode, 1 matrix, 2 centre, 3 spot |
| bit 4 | tell how far the exposure for the part below is. Only for services that set bit 4 of the first `sequence`. |

With bit 4, bits 4 and 5 of the last field of `A3R2` and `A3R3` say it: 0 nothing chosen, 1 on the
way, 2 done, 3 the scene in that part has changed.

For the tones of another program, the
service exposes as for a photo of several frames, makes the picture only as bright as the
highlights allow, and answers with a flat curve: factors of 4096 and slopes of 0. parfocal sends
the flag for tones only to services that advertise `A3Q3`. Older A52 services interpret any
nonzero value as an exposure lock.

`A3B1` asks how to take up to four photos now: four pairs of `i8`, first 1 if the photo has a
brightness correction, then that in tenths of a stop. This takes the place of the one in
`A3C1`, so parfocal adds that to it. The answer is `A3E1`, `u32 status` and for
each photo 4 × `u32` (frame lines, exposure lines, analogue and digital gain code) and 4 × `f32`
(gain of the sensor, gain of the image processor, gain for noise filters, exposure of the
shadows relative to the highlights). A photo that the sensor cannot take is all zero.

Bit 3 of the first `sequence` says that the service knows `A3X1`: the user has chosen one half of the
exposure, and the service sees to the other. It has no answer and holds from the next statistics on:

| Type | Content |
|-|-|
| u32 | 0 neither half, 1 the gain, 3 the time. These are the numbers of the Android library. |
| u64 | the time in nanoseconds, 10000 to 1000000000, or 0 |
| f32 | the gain of the sensor and the image processor together, 1 to 256, or 0 |

The service ends the session for other values. Its answers have both halves. On the Galaxy A52,
the chosen gain is a wish: the time stays a multiple of the flicker of the lamps, and the gain gives way.
With both halves by hand parfocal does not ask but locks the exposure with `A3C1`, and the answers go on
with the white balance. It does that for one half, too, when the service does not know `A3X1`.

`A3P1` plans a photo with flash. It has no answer and one `u32`, the sum of 1 to begin, 2 for a
flash also in good light, 4 if the lens can search, and later, in a message of its own, 8 when that search is over.
From the first of them on, the answers to `A3Q1`, `A3Q2` and `A3Q3` have three more fields at their end until the
connection closes: `u32` state, `u32` current for the LED in mA, and `f32` how many times brighter the LED
makes the scene.

| State | Meaning |
|-|-|
| 0 | no photo with flash |
| 8 | the service looks at the light without the LED |
| 1 | it finds the exposure in the light of the LED |
| 3 | the lens has to search in this light, until parfocal says 8 |
| 4 | the service finds the colour of this light |
| 5 | all is known, and the LED is off again |
| 9 | this answer is the exposure and white balance of the photo itself, not of a frame. The current is that of the main flash, and 0 means that the light is enough without it. |

In the states before the photo, the current counts from the frame of the answer on, like the exposure. parfocal
lights the LED as a torch for it, as bright as that can be. A new request to begin ends the one before.

With `hdr = true` in the profile, the sensor merges several exposures itself while a program asks for that
with `PrepareVideo`. Then 20 × `u16` follow each decision, also the one in the greeting, and come before all
other fields that were asked for: the numbers for the control of the sensor driver, `V4L2_CID_IMX616_HDR` for
the only sensor that parfocal does this with. They count for the same frame as the decision, whose time and
gain are those of the shortest exposure and only for the image processor. parfocal sends 0 for both in
`A3Q1`. The driver can change its mode for a decision and then leaves out up to three frames. If this service
fails, the stream starts over, and without the service it goes on with one exposure.

### Focus

A socket for the focus sends the same greeting. If the service can use phase images, a file
descriptor comes with its first byte (`SCM_RIGHTS`): a file of 3264512 bytes that both sides
share, because 3 MB in every frame are too much for a socket.

`A3F1` hands over what the lens control needs of one frame:

| Type | Content |
|-|-|
| u32 | sequence number, rising |
| u32 | flags, see below |
| i32 | lens position now, in the service's steps |
| f32, u32 | light index of the frame, the second time without its fraction |
| f32, u32, f32 | gain, frames per second, brightness in APEX units |
| u64 | exposure time in nanoseconds |
| f32, u32, u32 | gain, frames per second and lines of the readout for the start of the phase image |
| f32, u32 | gain and frames per second for its end |
| 4 × 25 × u64 | contrast windows: sums of brightness and of sharpness, each for both filters |
| 2 × 25 × u32 | how many pixels were counted in each window, for both filters |

| Flag | Meaning |
|-|-|
| 1 | the contrast windows are valid |
| 2 + 4 | the shared file has the phase image of this frame: 16 bits for each of the 472 pixels in a line, lines without gaps, the rest zero. The client writes it only while no request is open. |
| 0x100 | bits 4 to 6 (mode) and 12 to 14 (command) are valid. Follow the scene: mode 1, command 2. Search once: 0, 0. Rest: 0, 7. |

The answer is `A3S1`, 288 bytes:

| Type | Content |
|-|-|
| u32 | status |
| u32 | sequence number of the request |
| i32 | where the lens should go, in the service's steps |
| i32 | the same as a code for the lens driver |
| i32, u32, f32 | defocus, negative if the subject is nearer than the lens is set to, its confidence and the phase of the search. parfocal finds out with them whether the subject is too close. |
| u32 | 1 when the search is over |
| u32 | 2 sharp, 3 nothing sharp was found, others: not finished |
| 25 × 4 × u16 | the contrast windows for the next frames, as the image processor takes them |
| 12 × u32 | the settings of its two contrast filters |

`A3C2` has no answer: 9 × `u32`, namely left, top, width and height of what is shown, the same
for what should be sharp, and 1 if the second part is valid. Both are in pixels of the readout.

Before the first frame, parfocal sends three requests without contrast windows and without a
phase image, as stock Android does. Without them the lens starts to move two frames later.

The driver's code is not limited by the service. parfocal keeps it inside `lens_range` of the
profile and reports the position where the lens really is. `start` in the profile is the pair of
position and code that a new session begins with.

### Focus from everything the driver measured

A service that greets with `A3H4` gets the driver's statistics as they are, so it is made for one
driver. The Pixel 4a's needs that. Behind the name are `u32` status 0 and `i32` the code for the lens
driver to begin with; the rest of the 96 bytes is zero. The file for phase images comes with the
greeting as before, with any size up to 16 MiB. There are no requests before the first frame.

`A3F2` hands over a frame:

| Type | Content |
|-|-|
| u32 | sequence number of the request, rising by one |
| u32 | flags: 1 the shared file has the phase image of this frame, 0x10 search now, 0x20 search on request only |
| u32 | number of the frame, the same as in `A3Q1` to `A3Q3` |
| f32 | milliseconds from this frame to the next |
| 2 × u32 | exposure in lines and gain code of the frame |
| i32, f32 | where the lens was sent last, as a code for its driver, and how many frames before the start of this one. Below 0 when it was later. |
| 2 × u32 | bytes in a line of the phase image, and in all of it. The image is as the driver wrote it. |
| u32 | bytes of statistics, which follow |

The answer is `A3S2`, 304 bytes: `u32` status, `u32` sequence number of the request, `i32` code for
the lens driver, `u32` 2 sharp, 3 nothing sharp was found, others: not finished, `u32` 0, and the
280 bytes of the driver's block 0x800a, with the focus window and its filters for the next frames.
`A3C2` and `A3D3` are the same as above.

### Faces for both

`A3D3` goes to the sockets for exposure and for focus, has no answer and holds for all later
statistics. The 496 bytes behind the name are the result of the service that finds faces, see below.
For an exposure service with `A3Q1` or `A3Q2`, parfocal counts the places in the window of a zoom.
parfocal sends every result, also the one without faces after a face is gone. A touch wins over a
face: the service for exposure then has the part of `A3C1`, and that for focus the one of `A3C2`.
parfocal sends this only if the profile names a service for faces, so older services never get it.

### Lens shading

A lens darkens the edges of the picture, and not every colour alike. How much depends on the
light, so the gains in the tuning leave a tint. This service removes it. It sends no greeting and
keeps what it learned from earlier frames of its connection.

`C` and `u32` 0 begin a session, without an answer. `P` and `u32` 0 hand over a frame, always 77409
bytes with the first five:

| Type | Content |
|-|-|
| 2 × u32 | points of the mesh in a row and in a column, 17 and 13 |
| 2 × u32, u32 | width and height of a cell, and how many cells are between two points |
| 2 × u32 | how far the first point is left of the readout, and above it |
| 2 × u32 | width and height of the readout. All lengths are in its pixels. |
| 2 × u32 | width and height of the parts in which the brightness was measured, both even |
| 2 × u32, u32 | how many of them are in a row and in a column, 32 and 24, and 0 |
| 4 × u32, u32 | highest brightness that counts, 16382, and the bits of the measurements, 14 |
| u8, 16 × u8 | 255, and the lowest brightness that counts: 1 to 4, see `shading_light` in the tuning |
| 3 × u8, 3 × f32 | 0, 3, 0, and 0.4, 1, 1 |
| u8, 3 × u8 | 1 to change slowly from frame to frame, 0 for a single photo. Then zeros. |
| 7 × u32 | 0, 768 parts, 14 bits, 4 × 16383 |
| 3072 × 24 × u8 | the measurements as the hardware writes them, 768 of them, the rest zero |
| 4 × 221 × f32 | the gains of the tuning for red, green, green and blue, row by row |

The answer is `u32 status` and the corrected gains in the same order, from 1 to 8. parfocal uses
them together with the exposure and the white balance that were decided from the same frame. For a
photo it asks on another connection, with the newest measurements and the gains of the photo's tuning.
Photos with all pixels of the sensor keep the gains of the tuning.

### Faces

This service finds faces in the viewfinder and in recordings. It sends no greeting. parfocal gives
it the newest picture whenever it is idle, and no frame waits for it. Without it there are no faces.

`A3D1` hands over the brightness of a picture:

| Type | Content |
|-|-|
| u32 | sequence number of the frame |
| 2 × u32 | width and height of the copy, 320×240 at most |
| i32 | how the phone is held in degrees, or -1, which parfocal always sends |
| 2 × u32 | width and height of the readout |
| 4 × i32 | left, top, width and height of the part of the readout that the picture shows |
| 2 × u32 | width and height of what the places in the answer count in, here again the readout |
| u8 for each pixel | the brightness, line by line without gaps |

The answer is `A3D2`, 688 bytes:

| Type | Content |
|-|-|
| u32 | sequence number of the frame |
| u32 | 1 if the service left it out and repeats the last faces |
| u32 | the time that it took in microseconds, only for logs |
| 496 × u8 | the result for the services that decide exposure and focus |
| u32 | how many faces there are for apps, 10 at most |
| 10 × 4 × i32 | left, top, right and bottom of each |
| 10 × u8, 2 × u8 | how sure the service is, from 1 to 100. Then zeros. |

The result has `u64` number of the frame, `u32` count, and twice 10 faces: as found, and calmed down
over time. Each face is 6 × `u32`: a number that stays with it, how sure the service is, left, top,
width and height. Then come four zeros. A result with a count over 10 or a place over 16384 counts
as one without faces.
