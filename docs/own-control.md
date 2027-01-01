# Our own exposure, white balance and focus

Without a [control service](control-service.md) parfocal decides these itself, in `crates/parfocal-3a`. On the
Galaxy A52 the aim is to decide as the phone's Android does, so that its libraries are not needed.

## Where the numbers come from

Only from outside. Android's control ran as a service that gets statistics and gives decisions. It was asked about
computed scenes, and our few numbers were fitted to its answers. Nothing was taken from its code or its tuning data,
and no recorded picture was used for a fit.

- A scene is a map of 48 x 64 cells with smooth noise, coloured things, a light between warm and cool lamps and
  sometimes a window or a lamp in view, over 12 stops of light. The statistics are packed as the driver packs them,
  for the exposure that the service asked for. This closes the loop. An answer counts when it has settled.
- Flat grey over 17 levels of light gave the brightness without contrast. The same in quarter stops showed where the
  time changes in steps of one flash of the lamps (10 ms), and the highest gain.
- 6500 such scenes were fitted, and 990 others were kept for the check.

|number|where|found with|
|-|-|-|
|weight of the middle, share of the highlights|`MeanLumaExposure`|one fit for all cameras|
|`brightness`, `contrast`|`data/tuning`, for each sensor|linear fit to the scenes and flat grey|
|`steps`, `most_gain`|`data/tuning`, for each sensor|flat grey in quarter stops. Android rounds to whole flashes, so a step is the middle of the gains that give the same rounding|
|map of weights over colour, usual light|`white_balance.rs`|one fit for all cameras, as in learned colour constancy by histograms (Barron, ICCV 2015)|
|`colour_response`|`data/tuning`, for each sensor|the shift of the map with the smallest error|
|speed of small corrections|`MeanLumaExposure`|chosen so that 3 % flicker moves the exposure no more than Android's|

## Measuring

`cargo run -p parfocal-daemon --example own_control DIRECTORY TUNING` serves our control behind the protocol of
the control services, one socket for each camera and for photo and video. A client can then show the same scenes to it
and to Android's and compare the answers.

## How close it is

Statistics that the phone recorded in an ordinary room by day, at 1/16 to 16 times their light, shown to Android's
control and to ours. 15 scenes for each camera, none of them used for the fits. Mean of the differences without their
sign, in stops and percent.

|camera|photo|video|red|blue|
|-|-|-|-|-|
|main|0.05|0.08|0.8|1.3|
|ultra-wide|0.08|0.06|1.0|1.1|
|macro|0.05|0.05|1.4|1.2|
|front|0.05|0.04|5.9|6.1|
|depth|0.12|0.12|no colours|no colours|

Single scenes differ by up to 0.2 stops, for the depth camera 0.3. Under one light Android's answer for the front
camera changes by up to 15 % with the brightness alone. Ours does not follow that.

The light is measured behind the correction of the lens shading. Without one, the edges are half as bright for the
control as they should be, and the front camera gets 0.3 stops more than from Android. Each camera needs its own
[measured shading](own-tuning.md).
