# Measuring a camera without Android tuning

The public profiles leave RAW filtering off. A successful noise measurement
enables it for one sensor readout. Lens shading and colour need separate
measurements.

## Procedure

Work on a writable copy of the public `data` directory. Stop other camera
clients. Check `parfocal-ctl --data data list` for the label and the file that
will change. Use matching binaries and data. Older releases reject the new
TOML keys. The tool needs a 10-bit raw sensor with manual exposure and
gain controls, a matching profile, a gain model and a nominal black level.
The tool checks the output path and existing settings before the first
prompt. A successful measurement replaces only the section the tool
manages. No pictures are saved.

An earlier trial of `calibrate-shading` in the dark room rejected all five
A52 readings as too dark. Neither phone has had a successful chart or
flat measurement yet.

1. Clean the lens. Use an opaque cap or several layers of black card for the
   darks. Use an evenly lit sheet of matte white paper or a diffuse panel
   larger than the entire field for flats. Watch for your own shadow,
   lamp flicker and reflections. For Ultra-Wide a small sheet is unlikely to
   cover the field. A smooth radial illumination error is indistinguishable
   from the lens in a single flat.
2. Run `parfocal-ctl --data data calibrate-noise --device "Main Camera"`.
   Press Enter once with the lens covered, then again with the flat in place.
   Keep still through each sweep. The tool chooses five logarithmically
   spaced gains. It measures the four black levels and pooled temporal
   variance from dark pairs, and the shot slope from flat pairs. It adjusts
   exposure for the flat. If it reports clipping, dim the light or remove
   glare. If it reports darkness, increase illumination. Use a constant
   light source. The tool checks differences between corresponding rows
   because flicker can cause bands without changing the mean brightness.
3. Run `parfocal-ctl --data data calibrate-colour --device "Main Camera"`.
   Use a single steady warm lamp, then diffuse daylight with the lamp off.
   The blue to red ratio on grey must rise by more than 10% between lights
   so small measurement errors cannot decide the interpolation.
   At each light press Enter on the flat, then on a real ColorChecker Classic
   24-patch chart under the same light. Do not print a copy. Centre it within
   about 3% of the frame, long side parallel to a frame edge, filling 60–90%
   of that dimension. Keep the phone parallel to it. Quarter turns work.
   The G/R and G/B ratios from the centre of the flat and the grey patches
   must agree within 4%. A uniform mixture of two lamps cannot be detected.
   Turn off other lamps and exclude daylight when using the warm lamp.
   For Macro use a small chart or sufficient working distance for all 24
   patches. A passing fit still needs a second chart capture for validation.
4. Repeat with each label below. For Depth substitute
   `calibrate-shading` for `calibrate-colour`. One evenly lit flat suffices.
   It refuses to overwrite an existing two-light calibration. Restart the
   daemon with the calibrated directory after the measurements.

|Phone|Labels|Estimated time after setup|
|---|---|---|
|A52 4G|Main Camera, Ultra-Wide Camera, Built-in Front Camera, Macro Camera|5–10 minutes each|
|A52 4G|Depth Camera|2–4 minutes|
|Pixel 4a|Rear, Front|5–10 minutes each|

These are estimates. Nobody has completed the procedure yet.

The tool uses the largest available raw readout up to 17 megapixels when
one fits. The `[noise]` table records its width and height in `readout`.
The GPU filter and per-gain black levels apply only at that size. Other
sizes use the nominal black level and leave the filter off. Repeating the
measurement replaces the table. The tool rejects dark means over three
RAW10 codes from nominal, a rise over one code with gain, and uneven
darks. Across the five gains, shot slope divided by gain must stay within
a factor of 1.3 of its median. A real gain mode change may need separate
measurements.

The chart fit uses the published X-Rite Classic sRGB reference, linearized
with the sRGB transfer function. The three middle neutrals with identical
reference channels give G/R and G/B and a common exposure scale. A linear
least-squares fit to the 24 patches constrains each matrix row to sum to one.
The light is measured in sensor coordinates. Kelvin cannot be recovered
from an uncharacterized sensor and unknown lamps alone. Project grey-world
gains onto the segment between the two measured neutrals in log G/R, G/B
and use that same fraction for the matrix and four 17×13 lens grids. The
grids divide the centre level by local means, never darkening the centre.
The computed chart test applies two known casts and a known colour mixing
matrix to those published values and checks recovery within 0.01. It uses
a landscape chart at 4∶3 and a quarter turn at 16∶9, then reads the saved
two-light profile back through the normal parser. This checks the maths only.

## What could be compared on 31 December 2026

One Galaxy A52 RAW10 still per colour camera, each against the original Android
IPE output from that **same** request. The Ultra-Wide,
Front and Macro stills are from 23 December. The recordings contain the
manufacturer's data and are not published. Depth is monochrome and has no corresponding Android still here. There are no
paired Pixel pictures. No chart or uniform flat was in these captures.

The first pass on a PC used a numerical reconstruction of the uncalibrated
GPU path on the full readout. It subtracts black, meters every eighth pixel
in both directions, excludes clipped cells for grey world, does bilinear
demosaic and applies sRGB. It omits the shader's near-white correction.
One frame per camera cannot establish the usual error in daylight.

|Camera|Mean ΔE76|R, B gain error %|Meter demand EV|Mean Y ratio in stops|Corner / centre Y, ours / Android|Corner Δa*, Δb*|Fine variation, ours / Android|Coarse edges, ours / Android|
|---|---:|---:|---:|---:|---:|---:|---:|---:|
|Main|22.7|+1.8, −2.0|+1.75|−0.90|0.53 / 1.07|−1.3, −1.4|2.79 / 3.57|6.60 / 15.54|
|Ultra-Wide|32.8|−11.7, +9.1|+1.28|−0.95|0.86 / 2.12|−4.9, −15.1|4.45 / 1.93|11.08 / 26.27|
|Front|2.9|−34.8, −39.3|+4.89|+1.03|0.98 / 0.95|−0.5, +0.5|7.55 / 0.99|3.48 / 2.09|
|Macro|23.2|+4.8, +2.6|+1.43|−0.56|0.95 / 1.70|−3.7, −16.8|5.56 / 6.59|14.95 / 25.39|
|Depth|—|n/a|—|—|—|n/a|—|—|

* Compare full-range BT.601 Y and chroma averaged over 16×16 blocks,
  converted to CIELAB with D65 white. ΔE is distance to the rendering,
  not colour accuracy. Gains are relative to green, compared with the
  recorded BPS defect correction ratios. Front was almost black.
* Exposure is identical by construction. Meter demand is log2(0.16 / linear
  mean) before limits. It is not a measured difference in shutter speed.
  The other stop column is log2 of the ratio of encoded mean Y.
* Corners use the outer eighth on both axes, centre the middle quarter on
  both. Scene content still counts. These ratios cannot calibrate a lens.
* Fine variation is the tenth percentile of block means of absolute horizontal
  second differences in Y. Edges are the 99th percentile of absolute changes
  between adjacent horizontal block means. Both depend on contrast. Neither
  measures sensor noise or optical resolution directly.

For these rear stills the largest discrepancies are spatial falloff and tone,
then colour rendering. Replacing just grey world by the recorded gains changed
mean ΔE to 22.7, 31.2 and 23.8 on Main, Ultra-Wide and Macro. Front needs
dark calibration before judging colour. No stock values were used as fit targets.

## Exploratory noise measurements in a dark room

On kernel 7.4.0-sm7125-a52q-review33, using the installed
`parfocal-ctl capture-raw --device CAMERA --frames 2 --skip 6 --gain CODE --exposure LINES`
with sensor digital gain at unity, I measured the following **preview** modes.
No frame left the A52. Only the aggregate numbers were returned.

|Camera|RAW size|Gain codes, low to high|Temporal RMS at the shortest exposure, first and last gain, RAW10 codes|
|---|---|---|---|
|Main|2000×1128|32, 96, 181, 512, 1024|0.52, 2.43|
|Ultra-Wide|2000×1500|32, 64, 128, 256, 512|0.51, 2.88|
|Front|1632×1224|112, 768, 904, 992, 1008|0.49, 4.74|
|Macro|1280×720|256, 1024, 2912, 12288, 33129|0.43, 19.81|
|Depth|1280×720|256, 1024, 2912, 12288, 33129|0.42, 19.96|

For each gain the phone took two frames at 8 lines (Front clamped to 16)
and two at 1600 in the same stationary dark room. Take the first four pixels
of every 16 in two rows of every ten. Omit pairs whose mean reaches 512.
For a pair A, B use the mean of (A+B)/2 minus the existing black level
and the mean of (A−B)²/2. Fit the line through these two signal and variance
points. Its intercept and slope in RAW10 codes are `read` and `shot`.
The method follows photon transfer by frame differences (EMVA 1288).
Interpolate read standard deviation and shot slope linearly in gain.
The lenses were uncovered. The public profiles keep their original black levels.
At the first, third and fifth gain on each camera I repeated the capture at
800 lines as a check. The predicted temporal RMS was within 3% in all 15.
This checks dim scenes at these settings only. The lowest gains on Main
and Front gave unusually high shot slopes per unit gain. Front had less
than half a code of signal. None of these tables ship with the profiles.

## A second set of dark frames

At the middle gain on each camera I took two more frames at 1200 lines in
the same room. On the phone a scalar implementation of the filter processed
every thirteenth pixel in both directions, omitting a three-pixel border and
pairs with either signal at least 800 above black. Measure RMS as the square
root of half the mean squared frame difference. These results are for RAW10,
before demosaic, without a shading grid. The 50–61% reduction in temporal
RMS was measured on **dark frames** in the room. It says nothing about
daylight detail loss.

|Camera|Samples|RMS before|RMS after|Mean before|Mean after|
|---|---:|---:|---:|---:|---:|
|Main|13359|1.203|0.574|6.04|6.04|
|Ultra-Wide|17650|1.370|0.668|6.45|6.45|
|Front|11844|1.017|0.398|2.13|2.12|
|Macro|5346|4.188|1.833|26.24|26.18|
|Depth|5332|6.308|3.176|71.69|71.68|

The GPU uses a local linear estimator after J. S. Lee, *Digital Image
Enhancement and Noise Filtering by Use of Local Statistics* (1980). For
a 3×3 neighbourhood of pixels of the same Bayer phase, move the centre
towards the mean by the predicted noise variance divided by the observed
variance, capped at one. Metering still sees the input. Without a noise
measurement this step is off. No tree-free IFE noise block was changed.

## Filtering the recorded Android stills

For the numbers below the noise model was **fitted separately from each
still**. There were no matching temporal pairs. The fit used differences
between adjacent samples of each Bayer phase within 16×16 blocks, grouped
by signal level. Texture can look like noise in this estimate.

|Camera|Mean ΔE76 before → after|Fine variation before → after|Coarse edges before → after|
|---|---:|---:|---:|
|Main|22.68 → 22.61|2.79 → 1.11|6.60 → 6.41|
|Ultra-Wide|32.84 → 33.02|4.45 → 1.64|11.08 → 10.72|
|Front|2.90 → 3.49|7.55 → 3.08|3.48 → 3.35|
|Macro|23.23 → 24.04|5.56 → 2.10|14.95 → 14.84|

The filter reduced fine variation but also lowered edge contrast.
No chart was available to test the measured light line.

## Own settings for BPS and IPE

A `[processor]` section in a sensor's TOML file turns on the noise filters, the sharpening and the photo
processors where there is no `.tree` file. It has the measured noise of the sensor and three strengths each
for live pictures and photos. `stock/own.rs` makes the complete settings from them. Every part
that is not listed here leaves the picture as it is.

* IFE (live) or BPS (photo) apply black level, lens shading, white balance, colour matrix, the contrast curve and the
  sRGB curve.
* The spatial filter of IPE smooths differences up to `luma` and `chroma` standard deviations of the noise. This noise
  follows from the gain, the brightness, the curves and the correction of the lens shading, so it grows towards the corners.
* The filter over time keeps up to 3/4 of the earlier picture where a place in the quarter-size picture
  has changed by less than 1.5 levels plus two standard deviations of its noise.
* The sharpening adds `sharpness` times the difference from a Gaussian mean of one pixel, for photos of two. 2 is the
  most. Before that, 9 % (photos: 15 %) of the standard deviation of the noise is taken off each difference, so what is
  left of the noise stays as it is. Edges lose next to nothing. More than that cost detail and hardly removed noise.
* In photos, colours are mixed with those of the next smaller size, 7/8 in the largest size, half in the next and nothing
  below. This takes the coarse colour noise away that the filter cannot see.

The noise of live pictures also depends on how much IFE shrinks them. Parfocal calculates this for white noise, a
bilinear demosaic and the mean over the area. A new sensor therefore needs its measured noise and a
strength, which is 1 or less for live pictures. Measured on IFE's own pictures, the share of the noise of one raw pixel is:

|Camera|Calculated|Measured in the dark|Measured with light|
|---|---:|---:|---:|
|Main|0.38|0.25 to 0.26|0.44 to 0.48|
|Ultra-wide|0.41|0.29 to 0.30|0.44 to 0.56|
|Front|0.32|0.31 to 0.34|0.46 to 0.47|
|Macro|0.35|0.34 to 0.36|0.49 to 0.50|
|Depth|0.35|0.40|—|

The first two contain their colour matrix, which strengthens the noise 1.5 times. In the dark IFE cuts off a part of it
at black. With light there is up to 1.45 times as much noise as calculated. The reason is not known yet, and the
strengths make up for it.

Recordings use the settings of live pictures, at every frame rate. 4K has its own, because IFE shrinks it less and more
noise is left. It smooths luma four times and chroma twice as strongly as `live` says. The front camera's picture has
too few columns for 4K, so the IPE enlarges it. For that, the filter over time needs `blending_mode` 1 in the small
sizes: with 0 the IPE stalls. Why is not known. The pictures of other sizes are the same with both.

Measured in 4K in a dim room on 2 January 2027, one scene each. Noise is the standard deviation in flat places between
two pictures in a row, detail the difference of pixels 1, 2, 4 and 8 apart that two pictures have in common:

|Camera, gain|Noise before|ours|Android|Detail, ours|Android|
|---|---:|---:|---:|---|---|
|Front, 49|—|0.91|0.90|1.8, 3.5, 6.6, 11.6|1.9, 3.8, 7.1, 12.2|
|Front, 16, two stops too dark|5.38|0.95|1.67|2.1, 3.5, 5.5, 8.8|1.7, 3.3, 6.1, 10.3|
|Main, 3|2.40|0.58|0.71|5.4, 10.5, 18.8, 30.0|4.3, 8.2, 15.9, 27.7|


Three more settings stand at the top of the file and also work without `[processor]`:

* `lens_falloff = [a, b]` corrects a lens with the gain 1 + a r² + b r⁴ in all colours, r = 1 in the corners of a 4:3
  sensor. A grid measured with `calibrate-shading` or `calibrate-colour` replaces it.
* `tones = { contrast, knee }` shows light x as (1 + knee) x^contrast / (x^contrast + knee) before the sRGB curve, for
  IFE and BPS. It never clips. The GPU path does not have it yet.
* `colours` is one colour matrix for all lights, from balanced sensor colours to sRGB. Each row adds up to 1, so grey
  stays grey. Entries under `[[colour_matrix]]` from `calibrate-colour` replace it.

The noise of each camera comes from raw frames of a Galaxy A52. The other numbers were fitted on 1 January 2027
on pictures: our result against the Android picture of the same raw frame. No value was taken from the
manufacturer's tuning. All numbers below are for brightness from 0 to 255.

### Brightness

One falloff and one curve fit four indoor photos, with gains from 3.8 to 60.8. The rest differs by 0.03 to 0.12 stops
(median). The photo at gain 27 was not used for the first fit, which was off by 0.03 stops there. These photos show no
local tone mapping by Android, so there is none here either. In daylight from a window the same curve is right within
0.1 stops, as is a photo with flash. There are no raw frames from outdoors to compare with.

|Photo, gain|Mean before|ours|Android|
|---:|---:|---:|---:|
|3.8|9.2|13.8|11.0|
|27|60.4|112.9|112.2|
|31.75|55.7|103.5|104.1|
|60.8|22.3|39.1|37.1|

|Android's brightness|17|40|72|97|130|160|193|
|---|---:|---:|---:|---:|---:|---:|---:|
|Before|15|17|38|45|45|67|89|
|Ours|21|39|69|94|125|161|195|

The first four columns are from gain 60.8, the others from 31.75. "Before" is the GPU path, calculated on a PC. Very dark
parts come out too bright because BPS cuts off the noise below black, which raises the mean.

The other cameras, fitted in the same way. Every scene was weighted equally, the rest is the median in stops:

|Camera|Scenes|Rest|Mean of one photo before|ours|Android|
|---|---:|---:|---:|---:|---:|
|Ultra-wide|3|-0.11 to +0.09|63.4|119.2|118.1|
|Front|2|0.00 and +0.02|62.5|113.0|112.6|
|Macro|2|-0.01 and +0.02|64.3|98.1|98.4|

There is no Android picture of the depth camera, so it has neither a falloff nor a curve.

### Noise and detail

Photos, each from a recorded raw frame of which the Android picture is known, as "GPU path → ours (Android)":

|Camera|Gain|Noise, darker / brighter flat parts|Colour noise U, V|Detail, coarse to fine|Overshoot|
|---|---:|---:|---:|---:|---:|
|Main|31.8|2.78 → 1.77 (3.32) / 2.33 → 1.27 (1.60)|4.0, 2.3 → 0.4, 0.2 (0.2, 0.0)|.16 .04 .01 .00 → .21 .09 .02 .00 (.33 .14 .06 .04)|6 → 9 (36) %|
|Ultra-wide|12.1|3.62 → 2.11 (2.53) / 3.04 → 1.83 (1.56)|4.7, 3.0 → 0.5, 0.4 (0.2, 0.2)|.17 .09 .05 .04 → .21 .11 .08 .04 (.19 .06 .02 .01)|6 → 7 (8) %|
|Front|39.2|3.58 → 3.68 (3.22) / 2.87 → 1.76 (1.58)|3.8, 3.1 → 0.4, 0.3 (0.2, 0.1)|.26 .08 .03 .01 → .35 .16 .09 .06 (.42 .16 .06 .02)|— → 19 (11) %|
|Macro|16.9|4.86 → 3.31 (5.95) / 3.93 → 1.96 (4.71)|7.9, 4.0 → 0.4, 0.2 (0.6, 0.4)|.40 .33 .23 .14 → .37 .36 .32 .19 (.45 .38 .31 .19)|—|
|Depth|16|6.31 → 2.87 / 4.67 → 1.66|—|.15 .05 .03 .02 → .18 .08 .06 .04|—|

Live pictures of 1440x1080, recorded from our own IFE, as "before → after the filters":

|Camera, scene|Gain|Noise, middle / outside|Colour noise U, V|Flicker|Detail, coarse to fine|
|---|---:|---:|---:|---:|---:|
|Main, dark|128|4.65 → 1.09 / 6.18 → 1.20|5.3, 5.4 → 0.4, 0.4|4.96 → 0.65|—|
|Main, lit|8.2|1.81 → 1.12 / 2.22 → 1.35|2.1, 2.0 → 0.3, 0.3|2.04 → 0.74|1.19 1.61 1.92 1.92|
|Ultra-wide, dark|64|8.44 → 1.08 / 11.95 → 1.10|9.2, 10.2 → 0.7, 0.7|8.91 → 0.63|—|
|Ultra-wide, lit|23.1|5.94 → 1.06 / 8.45 → 1.19|8.2, 8.8 → 0.9, 1.0|7.67 → 0.83|1.04 1.14 1.33 1.02|
|Front, dark|114.6|5.68 → 0.93 / 7.68 → 1.10|5.4, 4.4 → 0.5, 0.5|6.38 → 0.66|—|
|Front, lit|42.7|6.11 → 2.50 / 7.54 → 3.19|6.7, 3.6 → 1.0, 0.6|7.76 → 2.10|1.36 1.92 2.42 2.59|
|Macro, dark|28.9|7.27 → 1.48 / 8.67 → 1.63|4.8, 5.3 → 0.4, 0.5|7.27 → 0.97|—|
|Macro, lit|2.9|2.86 → 1.41 / 3.27 → 1.65|1.9, 1.8 → 0.4, 0.4|3.31 → 0.95|1.08 1.39 1.59 1.56|
|Depth, dark|53.3|11.99 → 3.24 / 11.94 → 3.17|—|10.76 → 2.02|—|

* The live rows used to start from what Android's IFE gives to IPE. That one smooths the noise already, which hid two
  faults: the filters did not know of the digital gain, and sharpening made what was left of the noise stronger. In a
  dark room the main camera was noisier with the filters than without.
* In the same measure, Android's live pictures have noise of 2.9 to 4.0 on the main camera, 0.6 to 1.2 on the
  ultra-wide and 1.3 to 2.2 on the macro camera, but in other scenes.
* The GPU path was calculated on a PC and stays darker, which also makes its noise smaller.
* Detail of photos is the amplitude in textured blocks for four bands up to half a cycle per pixel, against a coarser band.
  The noise of the 16 flat blocks nearest in brightness and distance from the centre is subtracted. An average over all
  flat blocks left nothing of a known texture at high gain.
* `luma` of the live pictures is the lowest of 0.5, 0.7, 0.85 and 1 that left little noise and kept the detail of the
  lit scene: 0.5 for the main camera, 0.7 for the ultra-wide, 0.85 for front and macro and 1 for the depth camera.
* Detail of live pictures is what the picture has in common with the mean of eight later frames, in the same bands. 1 is
  the detail of IFE's picture, and sharpening makes it more.
* The depth camera is nearly grey and has no Android picture. Its frames are our own.

These rows are older than the next table, which has the present sharpening and colours.

### Detail against Android

Photos from recorded raw frames, as "before → now (Android)", 2 January 2027. Texture is a share of Android's, for
structures of about 8 and 5 pixels. The colour error is the difference from Android's colours over their own spread.

|Camera, gain, frames|Texture, 8 / 5 pixels|Overshoot|Noise, darker / brighter flat parts|Colour error|
|-|-|-|-|-|
|Main, 26, 3|.83 / 1.11 → 1.10 / 1.46|11 → 22 (23) %|1.4 / 1.4 → 1.2 / 1.3 (2.5 / 2.2)|.87 → .69|
|Main by day, 1|.67 / .69 → .87 / .92|6 → 12 (13) %|1.5 / 1.7 → 1.4 / 1.6 (2.7 / 2.5)|.85 → .73|
|Ultra-wide, 4, 3|.63 / .64 → .84 / .88|7 → 13 (13) %|2.9 / 2.5 → 2.0 / 1.7 (4.4 / 4.3)|.78 → .50|
|Ultra-wide by day, 1|.67 / .79 → .82 / 1.00|8 → 12 (13) %|2.5 / 2.2 → 2.2 / 2.1 (3.2 / 2.4)|.85 → .69|
|Macro, 2, 3|.61 / .59 → .69 / .82|—|1.0 / 1.0 → 1.5 / 1.4 (2.7 / 2.5)|.86 → .56|
|Front, 12, 3 (Android 5)|.71 / .73 → .83 / .82|10 → 11 (11) %|2.1 / 2.0 → 1.4 / 1.3 (2.8 / 2.3)|.90 → .74|
|Front, 39, 1|.81 / 1.22 → .90 / 1.25|19 → 20 (11) %|3.6 / 3.2 → 2.5 / 2.3 (3.4 / 2.9)|.95 → .82|

* Changed one at a time on the same frames, the sharpening was too narrow, and the colours were mixed with the smaller
  sizes too often. The tones and the noise filter were not the cause.
* The Macro recording has hardly any structures of 8 pixels and less: what two raw frames have in common there is a
  quarter of the noise of each. So these shares mostly compare noise, which Android keeps beside edges. Counting only
  what goes together with the mean of the raw frames, structures of 8 to 14 pixels had .81 to .86 of Android's contrast.
  The noise filter took most of that, so `luma` is 0.8 for this camera, which gives .90 to .93. At a gain of 17 that
  leaves 4.8 levels of noise, Android 6.2. Sharpening with a mean of 3 pixels instead of 2 would give another .07, but on
  the other cameras the overshoot then exceeds Android's.
* `chroma` of photos is 6 instead of 3. With the same mixing that takes away 10 to 30 % of the colour noise, and
  coloured edges get at most 4 % wider.
* Coloured edges were 12 to 14 colour pixels wide, Android's 6 to 9, because the largest size took most of its colours
  from the smaller ones at any noise. With a calculated noise of less than 4.5 levels in the colours it now takes less in
  proportion. That makes edges 11 wide with the ultra-wide camera at gain 4, 8 to 9 with the macro and the front camera.
  The colour noise rises from .27 to .42 levels with the ultra-wide camera (Android .62), from .06 to .31 with the macro
  camera (.45) and from .07 to .41 with the front camera (.28). Macro and front were measured with a limit of 5.
* With more noise, as with the main camera at gain 26, edges stay 13 to 14 wide. Android smooths even parts and leaves
  edges alone. Our noise filter mixes every pixel the same, whatever its thresholds are, and the reason is not known.
* At high gain a share over 1 is partly noise, and Android smooths more there.

### HDR photos

Without the unpublished helper, an HDR photo takes the frames of a merged one, at least three, and one that is three
stops darker. `parfocal-pipeline/src/hdr.rs` takes the light from the darker frame where the merged one is white. Less
light there than can fill a pixel means that something moved, and then the merged frame stays. The larger range is
pressed into a raw frame again by the brightness of the surroundings, after
[He and others, 2010](https://doi.org/10.1007/978-3-642-15549-9_1). Brightness up to a quarter of white stays as it is.
The rest of the way is that of every photo.

`auto` makes such a photo when the viewfinder has enough white and enough dark parts: of its 64x48 cells, 1 % have a
colour above 0.9 of white and 10 % less light than 0.02. Once chosen, three quarters of both are enough, so that it does
not flip. `plain` never makes one, and neither does a photo beside a recording. Counted on 2 January 2027, the recorded
frames at the brightness of our viewfinder:

| Scene | White cells | Dark cells | HDR |
|-|-|-|-|
| Four recorded scenes with large white parts, 5000 K | 1.8 to 2.2 % | 20 to 29 % | all |
| 17 other recorded scenes, by lamp light, by day, at night and with flash | 0 to 0.6 % | 0 to 3 % | none |
| Live in a dark room with a small light, with the LED and without it, four cameras | 0 to 0.7 % | 0 to 22 % | 0 of 975 frames |
| The same with the ultra-wide camera, 1.5 and 1.7 stops brighter | 1.4 to 2.3 % | 12 to 14 % | all, once the brightness was reached |

Not tried live yet: a window by day and the sun.

Measured on 2 January 2027 on raw frames of a dark room with a lamp, against the mean of three darker frames:

| | Main | Ultra-wide |
|-|-|-|
| White pixels before → after (in the darker frame) | 11.1 → 0.7 (0.7) % | 4.9 → 0.6 (0.6) % |
| Colour error there before → after | 25 → 0.3 % | 33 → 0.5 % |
| Contrast of fine detail there before → after | .25 → .81 | .27 → .65 |

Dark parts do not change. With the darker frame moved by 6 and 12 pixels, contrast and colours stay and fine detail
fits slightly worse. In a computed picture, the rim that stays white on the bright side of a hard window edge is 12
pixels wide. It was 45 until hard edges counted more, which takes up to 6 % of the contrast of detail in bright parts.
Somebody who passes the window only while the darker frame is taken leaves a grey spot with 0.4 to 0.6 of the light
around it. The narrower rim makes that spot 7 % darker if it is 20 pixels wide and 3 % brighter at 80. Somebody in the
normal frames stays as bright as before or gets up to 6 % brighter.
Beside a running viewfinder, in a room without bright parts, three photos each:

| Camera, gain, exposure | Frames | Until the photo is there | Free memory falls by | Longest gap of the viewfinder |
|-|-|-|-|-|
| Main, 17, 30 ms | 6 | 1.8 to 1.9 s | 0.58 GB | 67 ms |
| Ultra-wide, 7, 40 ms | 6 | 1.5 s | 0.46 GB | 112 ms |
| Front, 41, 70 ms | 6 | 1.4 to 1.5 s | 0.33 GB | 141 ms |
| Macro, 10, 50 ms | 6 | 1.0 s | 0.24 GB | 100 ms |

Not tried yet: daylight, a hand-held phone and people in the picture. There is no comparison with Android's HDR photos.

### Photos with 64 and 32 megapixels

The sensor can also read every pixel instead of joining four of one colour, and then makes a normal mosaic itself.
`[processor.all_pixels]` has the noise of that readout, its strengths and `below_gain`: from that gain on, a photo
with all pixels is a normal one that the processor enlarges. Without the section, a camera has no such photos.

Measured on a Galaxy A52 on 2 January 2027, on pairs of raw frames of still scenes at night with a lamp:

|Camera|Readout|Variance for each code of signal and step of gain|Standard deviation in the dark at gain 1, 16|
|---|---|---:|---:|
|Main|4624x3468|0.034|0.4, 1.1|
|Main|9248x6936|0.18 to 0.20|0.4, 1.8|
|Front|3264x2448|0.045 to 0.06|0.5, 1.9|
|Front|6528x4896|0.05 to 0.08|0.4, 2.6|

The numbers are means over the four places of the mosaic. In the full readout, red and blue of the main camera have up
to 2.9 times the variance of green. The noise is also coarser: on the front camera, a mean over 4x4 pixels behind BPS
leaves 0.53 to 0.70 of it, and 0.41 to 0.45 in a normal photo.

What one photo has in common with the mean of six others with all pixels, no filters and the lowest gain, as the
correlation of the differences at 1, 2, 4 and 8 pixels of the large photo. Every frame of a row had the same exposure.
The normal photo is merged from as many frames as parfocal takes at that gain:

|Camera, gain|All pixels, ours|Normal and enlarged, ours|Frames|All pixels, Android's settings|
|---|---|---|---:|---|
|Main, 1|.60 .87 .97 .99|.53 .78 .91 .96|1|.39 .75 .90 .97|
|Main, 2|.54 .81 .91 .94|.51 .72 .86 .94|3|.35 .62 .83 .92|
|Main, 4|.54 .82 .92 .96|.48 .68 .82 .92|3|.49 .72 .85 .94|
|Main, 8|.55 .81 .91 .95|.59 .81 .90 .94|5|.52 .74 .87 .94|
|Main, 16|.53 .78 .89 .94|.58 .76 .87 .93|5|.51 .74 .87 .94|
|Front, 2|.16 .42 .70 .88|.10 .23 .46 .74|3|.07 .21 .57 .86|
|Front, 4|.09 .26 .49 .70|.10 .23 .46 .75|3|.12 .31 .54 .73|
|Front, 8|.06 .20 .45 .68|.13 .28 .54 .81|5|.13 .31 .54 .74|
|Front, 16|.04 .14 .32 .54|.11 .25 .50 .78|5|.10 .21 .40 .65|

* Below gain 8 all pixels are ahead, on the front camera at gain 4 about equal. From 8 on, the merged frames are ahead
  on the front camera and about equal on the main one. That is why `below_gain` is 8. The front camera saw little
  contrast, so only the columns of a row compare with each other.
* `luma = 3` is where the number stops rising: 1, 1.5 and 2 leave more noise, 4 gains little. `sharpness = 1` would
  bring up to 0.04 more, but 2 is there because fine detail is weak: on the main camera, differences at 1 and 2 pixels
  are 50 to 65 % smaller than in an enlarged photo of one frame, and their noise is 60 to 70 % smaller.
* On the front camera, Android's settings keep more from gain 4 on. On the main camera they give those differences two
  to three times the contrast at gain 4 and 16, with three to five times the noise. There was no photo by Android
  itself with that many pixels to compare with, only its settings on our raw frames.
* Only a lamp at night was tried. Daylight, movement and a hand that shakes are open.

### Colours

Only the main and the ultra-wide camera have a matrix. The one of the ultra-wide camera was fitted like the one below and goes 0.78 of
the way. For the macro and the front camera, the recordings of today showed no gain from a matrix.

The matrix of the main camera comes from eight photos: four under warm lamps (2300 to 2700 K), three with flash and one
in daylight from a window. They mostly show beige and grey, hardly any red or blue and no green, which is too little for
a free 3x3 fit. The starting point is therefore the mean of the matrices that Raspberry Pi measured with colour charts for five
other sensors (`ccm` in the [libcamera files](https://github.com/raspberrypi/libcamera/tree/main/src/ipa/rpi/vc4/data)
of imx219, imx296, imx477, imx708 and ov5647), at 4300 K. The fit sets one number, how far to go from grey to that mean: 0.84.
Leaving out all photos of one light changes their error by at most 0.3 levels, and neither more free numbers nor one
matrix per light gained more than that.

|Photo|Distance from grey: before|matrix|complete|Android|Error in U and V: before|matrix|complete|GPU path|
|---|---:|---:|---:|---:|---:|---:|---:|---:|
|Lamp, gain 31.75|9.0|15.8|26.1|28.3|19.4|13.0|6.2|15.1|
|Lamp, gain 27|8.6|15.5|25.5|19.4|11.5|6.6|7.6|6.9|
|Lamp, gain 60.8, over 2 stops too dark|3.9|6.0|13.6|13.4|10.3|8.9|11.6|8.5|
|Flash|2.8|4.9|4.6|5.7|7.3|8.7|2.3|3.7|
|Window|2.0|3.6|3.0|2.7|2.4|3.1|1.6|1.7|

"Before" and "matrix" use Android's white balance for the same frame. "Complete" and the GPU path have the matrix and our
own white balance with its warmth, see [own control](own-control.md#warm-light). Most of what the matrix left was not
saturation but this warmth.

The programs of both photo processors and of the filter over time still need the driver's template files,
which come from Android.

### Merged photos

Without the unpublished helper, `parfocal-pipeline/src/merge.rs` merges similar raw frames into one, after
[Hasinoff and others, 2016](https://hdrplusdata.org/hdrplus.pdf) and [Monod and others, 2021](https://doi.org/10.5201/ipol.2021.336).
It needs `read` and `shot` of `[processor]`. Tiles find the motion, a smooth motion of the whole picture is fitted to
them, and blocks of 8x8 pixels per colour are averaged by frequency. Where a frame differs by more than noise, it
counts less. The merged frame is developed like a single one, with the gain divided by the frames that went in.

While the viewfinder's exposure still settles, the frames differ in light. Up to twice or half the light of the first
one is scaled to it, and its noise too. Where a brighter frame is white, it does not count. Measured on 2 January 2027
with recorded bursts of three frames from all four cameras, two of them changed on the computer, not yet with a real
viewfinder. Noise left of one frame, without the coarsest:

| Light of the others | By another exposure time | By another gain |
|-|-|-|
| 2 times | 48 to 54 % | like the same |
| 1.4 times | 52 to 58 % | like the same |
| the same | 58 to 64 % | |
| 1 / 1.4 | 65 to 71 % | like the same |
| half | 73 to 83 % | like the same |

White parts stay within 0.8 % of white of those from equal frames, and a moving block leaves no more than with them.

The photo takes one frame if the noise of middle grey is under 2 %, three under 4 %, otherwise five.

In the night mode there are as many frames as bring the noise of middle grey to 2 %, if five are not enough, and at
most 12. The last ones come after the shutter, and all are fitted to the one in the middle. Their exposure is that
of the viewfinder. Measured beside a running viewfinder on 2 January 2027, three photos each:

| Camera, gain, exposure | Frames | Until the photo is there | Free memory falls by | Longest gap of the viewfinder |
|-|-|-|-|-|
| Main, 21, 20 ms | 11 | 2.5 s | 0.85 GB | 38 ms |
| Ultra-wide, 6.5, 40 ms | 12 | 2.1 to 2.2 s | 0.68 GB | 40 ms |
| Macro, 8, 50 ms | 12 | 1.2 to 1.4 s | 0.34 GB | 50 ms |
| Front, 38, 70 ms | 12 | 1.8 s | 0.46 GB | 70 ms |

Nine raw frames of a nearly dark room at gain 116 leave 31 to 47 % of the noise of one (ideal: 33 %). Of a piece that
moves by 4 to 134 pixels per frame, up to 2 % of a visible difference stays, like with five frames. A movement that is
fainter than the noise of one frame gets blurred. This has not been compared with Android's night photos yet.

Measured on 2 January 2027 on the Galaxy A52, three frames against Android's photo of the same burst. Its
front photo had two more, which were not recorded:

| Camera, gain | Noise, one frame | Noise, merged | Noise, Android |
|-|-|-|-|
| Main, 27 | 1.5 to 2.0 | 1.0 to 1.4 | 1.5 to 2.5 |
| Ultra-wide, 5 | 1.2 to 2.7 | 1.0 to 1.9 | 2.7 to 4.5 |
| Macro, 2.5 | 0.8 to 1.6 | 0.6 to 0.9 | 1.1 to 2.7 |
| Front, 12 | 1.7 to 3.4 | 1.0 to 2.1 | 1.4 to 2.8 |

Noise is the standard deviation of brightness in flat parts of the finished photo, in steps of 255, from dark to
bright, with the sharpening before [the last change](#detail-against-android). Android has less colour noise on the
main and front cameras. In the raw
frames, five at gain 116 leave 40 to 49 % of the noise (ideal: 45 %). A piece moved by 4 to 134 pixels per frame
leaves up to 4 % of a difference that is itself hidden in noise, and up to 2 % of a visible one.

## Hardware limits

This section is from before the settings above.

The tree-free IFE already accepts a black offset, gains, matrix, sRGB and
lens grid. It now receives interpolated grids. The public BPS and IPE paths
cannot safely substitute a short list of controls for a complete program.
In the A52 driver, clearing a BPS block bit leaves the template's settings.
IPE also uses a template for input geometry and parts of its processing.
An unused control is not a neutral operation.

|Block|Available from measurements|Still needed|
|---|---|---|
|BPS black, white balance, linearization and shading|Black and gain, grey patches, flat grids|Linearity ramp and saturation per mode, mesh origin and crop verification including split readouts|
|BPS ABF and HNR|Variance versus RAW signal|RAW-to-LUT units, flat residual by radius, distance and edge response on a slanted edge, supported bypass for the remaining controls|
|IPE matrix and gamma|Chart matrix and standard sRGB transfer|Confirm BPS output colour space, quantization and transfer with a ramp|
|IPE ANR, TF and sharpening|A starting noise estimate before demosaic|Measure luma/chroma noise after BPS at each pyramid level, edge spread and overshoot, then moving and static pairs for temporal rejection|

Do not use a partial program on the phone. A job that fails to acknowledge
can require a reboot. Android tuning comparison tests cover the original
programs only.

## Regression checks

* On a PC the recorded Android checks passed (7 tests), as did the
  full-readout BPS and still checks (6) and the other recorded and unit
  tests of the stock modules (38). For the light sweep, set
  `PARFOCAL_TREES` to a directory of links to the five recorded video
  trees.
* With filtering off, `gpu_matches_scalar` ran with the Vulkan shader
  from revision `e6c1ad2` and the new specialization. All 168 sets of
  active output bytes and frame statistics matched. These are computed
  Bayer inputs under software Vulkan. No phone GPU timing or end-to-end
  stock photo equality follows from this.
* With filtering on, `computed_noise_filter_matches_scalar_at_tile_edges`
  compared bilinear and Malvar demosaic at four sizes, with an additional
  shaded case. Statistics were unchanged and each output byte was within
  one code of the scalar reference.

## Other trials

Sharpening barely changed coarse edge contrast and increased fine variation.
A normalized Reinhard curve helped the rear stills but worsened Front from
+1.03 to +1.88 stops relative to Android. A limit of 90% on the green 99th
percentile would have left every exposure unchanged. None of these changes
are enabled.
