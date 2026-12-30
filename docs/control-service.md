# Control services

A program outside parfocal can decide exposure, white balance, focus and lens shading. On the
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
`A3B1`.

`A3Q1` hands over the statistics of one frame:

| Type | Content |
|-|-|
| u32 | sequence number of the frame, counted from the start of the stream |
| u64 | time in microseconds, only for logs, 0 if unknown |
| u32 | exposure lines of this frame, 0 if unknown. The service only checks them. |
| u32 | analogue gain code of this frame |
| u32 | length of the statistics, 302216 |
| | the statistics: the driver's `QCIS` container with the blocks up to type 0x8004 |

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

`A3C1` has no answer and holds for all later statistics: `f32` brightness correction in stops,
`u32` 1 to lock the exposure, 4 × `f32` left, top, width and height of the part that counts, as
fractions of the readout. All zero means the whole picture.

`A3B1` asks how to take up to four photos now: four pairs of `i8`, first 1 if the photo has a
brightness correction, then that in tenths of a stop. The answer is `A3E1`, `u32 status` and for
each photo 4 × `u32` (frame lines, exposure lines, analogue and digital gain code) and 4 × `f32`
(gain of the sensor, gain of the image processor, gain for noise filters, exposure of the
shadows relative to the highlights). A photo that the sensor cannot take is all zero.
