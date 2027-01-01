# Our own exposure, white balance and focus

Without a [control service](control-service.md) parfocal decides these itself, in `crates/parfocal-3a`. On the
Galaxy A52 the aim is to decide as the phone's Android does, so that its libraries are not needed.

## Where the numbers come from

Only from outside. Android's control ran as a service that gets statistics and gives decisions. It was asked about
computed scenes, and our few numbers were fitted to its answers. Nothing was taken from its code or its tuning data,
and no recorded picture was used for a fit, except for `warmth`.

- A scene is a map of 48 x 64 cells with smooth noise, coloured things, a light between warm and cool lamps and
  sometimes a window or a lamp in view, over 12 stops of light. The statistics are packed as the driver packs them,
  for the exposure that the service asked for. This closes the loop. An answer counts when it has settled.
- Flat grey over 17 levels of light gave the brightness without contrast. The same in quarter stops showed where the
  time changes in steps of one flash of the lamps (10 ms), and the highest gain.
- 6500 such scenes were fitted for photos and 5250 for videos. 1440 others were kept for the check.
- In photos Android looks most at the middle. In videos it takes the mean of the whole picture, so these have numbers
  of their own.

|number|where|found with|
|-|-|-|
|weight of the middle, share of the highlights|`MeanLumaExposure`|one fit for all cameras|
|`brightness`, `contrast`|`data/tuning`, for each sensor, for photos and for videos|linear fit to the scenes and flat grey|
|`steps`, `most_gain`|`data/tuning`, for each sensor|flat grey in quarter stops. Android rounds to whole flashes, so a step is the middle of the gains that give the same rounding|
|map of weights over colour, usual light|`white_balance.rs`|one fit for all cameras, as in learned colour constancy by histograms (Barron, ICCV 2015)|
|`colour_response`|`data/tuning`, for each sensor|the shift of the map with the smallest error|
|`warmth`|`data/tuning`, the same for all|pictures, see [warm light](#warm-light)|
|speed of small corrections|`MeanLumaExposure`|chosen so that 3 % flicker moves the exposure no more than Android's|
|time of a lens move|`control.rs`|the Galaxy A52's main camera at 240 frames/s: the picture shows nothing of a move after 4 ms and all of it after 12 ms|

## Warm light

Android's pictures of lamps stay warm. Grey things are still 0.18 to 0.35 stops too red there with the white balance that
Android reports for the same frame. `warmth` in the tuning file adds this to our automatic white balance:

    warmer = log2(blue gain / red gain), with the gains as the Samsung GW1P would need them, at least 0
    red gain x 2^(warmth x warmer), blue gain x 2^(-0.7 x warmth x warmer)

It is 0 from about 5500 K on. One number for all lights was fitted on eight photos of the main camera. With Android's
gains 0.16 is best. With ours it is 0.12, because they already have up to 0.12 stops too much red under lamps. The file
has 0.14. Error in U and V against Android, with Android's gains:

|Photos|without|0.14|best cast for each photo|
|-|-|-|-|
|Main, 4 with lamps|11.4|4.1|4.1|
|Main, 3 with flash|7.8|4.1|2.6|
|Main, window|3.1|2.5|2.3|
|Ultra-wide, lamp, not used for the fit|10.8|5.2|4.6|
|Macro, lamp, not used for the fit, no matrix|18.4|10.5||
|Front, 2 by day, not used for the fit, no matrix|4.7|3.7||

Each scene of the main camera left out of the fit once: 4.0 on average. Fitted on the lamps alone, the flash comes out
as well as above. The other way round, the lamps get much too warm. The index of the light explains nothing more: with it,
photos that were left out got worse. With our own gains, one scene with lamps gets too warm, since these were already 8 %
too red there.

Our white balance itself is wrong where a manual exposure leaves the picture over two stops too dark: blue has one step of
the sensor there, and the gain for it came out 44 % too high. With automatic exposure it was within 9 % of Android's on
the photos of the main camera.

A lock keeps what was shown. White balance that the user or an app sets is used as it is, and the `WhiteBalance` that
D-Bus reports has the warmth in it, so it can be set again without a change. Nothing is added to the decisions of a
control service or with measured colour matrices, which an imported tuning has.

## Measuring

`cargo run -p parfocal-daemon --example own_control DIRECTORY TUNING` serves our control behind the protocol of
the control services, one socket for each camera and for photo and video. A client can then show the same scenes to it
and to Android's and compare the answers. Take `warmth` out of TUNING for that, since Android reports its gains without it.

## How close it is

Statistics that the phone recorded in an ordinary room by day, at 1/16 to 16 times their light, shown to Android's
control and to ours. 15 scenes for each camera, none of them used for the fits. Mean of the differences without their
sign, in stops and percent.

|camera|photo|video|red|blue|
|-|-|-|-|-|
|main|0.07|0.09|1.1|1.1|
|ultra-wide|0.10|0.07|0.9|1.0|
|macro|0.05|0.11|1.2|0.6|
|front|0.03|0.03|4.0|3.4|
|depth|0.16|0.26|no colours|no colours|

Single scenes differ by up to 0.3 stops in photos and 0.5 in videos, for the depth camera 0.6. Under one light Android's
answer for the front camera changes by up to 15 % with the brightness alone. Ours does not follow that.

In front of the cameras, with Android's picture tuning for both and 45 pictures each, ours was 0.2 stops or less from
the mean of the runs before and after it with Android's control. These two differed by up to 0.5 stops, since the
daylight changed. The gains for red and blue differed by up to 7 % for the front camera and 5 % for the others. Ours needed 0 to
6 pictures until the exposure was steady, Android's 6 to 32. The focus took 23 to 28 pictures and ended within 11 steps
of Android's, which needs 7 to 18 with the phase pixels of the sensor.

The light is measured behind the correction of the lens shading. Without one, the edges are half as bright for the
control as they should be, and the front camera gets 0.3 stops more than from Android. Each camera needs its own
[measured shading](own-tuning.md).
