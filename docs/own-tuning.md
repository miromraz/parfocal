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
* The sharpening adds `sharpness` times the difference from a Gaussian mean of one pixel. 2 is the most.

Three more settings stand at the top of the file and also work without `[processor]`:

* `lens_falloff = [a, b]` corrects a lens with the gain 1 + a r² + b r⁴ in all colours, r = 1 in the corners of a 4:3
  sensor. A grid measured with `calibrate-shading` or `calibrate-colour` replaces it.
* `tones = { contrast, knee }` shows light x as (1 + knee) x^contrast / (x^contrast + knee) before the sRGB curve, for
  IFE and BPS. It never clips. The GPU path does not have it yet.
* `colours` is one colour matrix for all lights, from balanced sensor colours to sRGB. Each row adds up to 1, so grey
  stays grey. Entries under `[[colour_matrix]]` from `calibrate-colour` replace it.

The noise of the main camera comes from raw frames of a Galaxy A52. The other numbers were fitted on 1 January 2027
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

### Noise and detail

|Main camera|Gain|Noise, darker / brighter flat parts|Colour noise U, V|Flicker|Detail, coarse to fine|Overshoot|
|---|---:|---:|---:|---:|---:|---:|
|Live 1440x1080, before the filters|31.75|2.55 / 2.10|8.3, 4.9|2.31|.21 .08 .04 .02|3 %|
|ours|31.75|1.01 / 0.73|1.0, 0.7|0.49|.28 .14 .08 .04|14 %|
|Android|31.75|4.02 / 2.89|1.7, 0.8|2.01|.29 .17 .13 .06|28 %|
|Live, before the filters|60.8|3.86 / 3.98|9.2, 7.9|4.03|.21 .13 .11 .09|8 %|
|ours|60.8|1.31 / 1.59|1.0, 0.9|0.73|.19 .09 .08 .06|6 %|
|Android|60.8|3.10 / 3.48|1.0, 1.1|2.37|.22 .09 .07 .06|10 %|
|Photo 4624x3468, GPU path|27|2.66 / 2.24|3.4, 2.1|—|.19 .06 .01 .01|6 %|
|ours|27|2.65 / 1.77|0.3, 0.2|—|.24 .12 .07 .05|11 %|
|Android|27|2.43 / 1.48|0.1, 0.2|—|.33 .17 .10 .05|23 %|
|Photo, GPU path|31.75|2.78 / 2.33|4.0, 2.3|—|.16 .04 .01 .00|6 %|
|ours|31.75|2.30 / 1.55|0.4, 0.1|—|.20 .08 .04 .00|9 %|
|Android|31.75|3.32 / 1.60|0.2, 0.0|—|.33 .14 .06 .04|36 %|
|Photo, GPU path|60.8|4.93 / 3.76|4.7, 3.3|—|.22 .17 .09 .04|—|
|ours|60.8|2.06 / 3.74|0.4, 0.3|—|.24 .14 .11 .07|—|
|Android|60.8|3.11 / 2.56|0.2, 0.1|—|.20 .17 .12 .06|—|

* The live rows start from recorded inputs of IPE. Brightness and colours were first fitted to the Android
  picture, in place of our own IFE. The photos are as they come out. The GPU path was calculated on a PC and stays
  darker, which also makes its noise smaller.
* Detail is the amplitude in textured blocks for four bands up to half a cycle per pixel, against a coarser band.
  The noise of the 16 flat blocks nearest in brightness and distance from the centre is subtracted. An average over all
  flat blocks left nothing of a known texture at high gain.
* The matrix below is not in these rows. It makes the noise before the filters 1.45 times as strong in brightness and 1.95 times
  in colour, measured behind BPS.

### Colours

The matrix of the main camera comes from eight photos: four under warm lamps (2300 to 2700 K), three with flash and one
in daylight from a window. They mostly show beige and grey, hardly any red or blue and no green, which is too little for
a free 3x3 fit. The starting point is therefore the mean of the matrices that Raspberry Pi measured with colour charts for five
other sensors (`ccm` in the [libcamera files](https://github.com/raspberrypi/libcamera/tree/main/src/ipa/rpi/vc4/data)
of imx219, imx296, imx477, imx708 and ov5647), at 4300 K. The fit sets one number, how far to go from grey to that mean: 0.84.
Leaving out all photos of one light changes their error by at most 0.3 levels, and neither more free numbers nor one
matrix per light gained more than that.

|Photo|Distance from grey: before|ours|Android|Error in U and V: GPU path|before|ours|ours with Android's cast|
|---|---:|---:|---:|---:|---:|---:|---:|
|Lamp, gain 31.75|9.0|15.8|28.3|23.6|19.4|13.0|3.5|
|Lamp, gain 27|8.6|15.5|19.4|15.2|11.5|6.6|7.8|
|Lamp, gain 60.8|3.9|6.0|13.4|10.5|10.3|8.9|4.0|
|Flash|2.8|4.9|5.7|6.5|7.3|8.7|2.1|
|Window|2.0|3.6|2.7|2.5|2.4|3.1|1.7|

Most of what is left is not saturation. Android leaves a warm cast on grey: under lamps about +0.27 stops of red and -0.15 of blue,
with flash +0.12 and -0.11, in daylight almost none. It also differs between photos: at gain 27 the mean is too strong. A matrix that keeps grey cannot do that, the white balance would
have to. Without it, grey and nearly grey scenes come out slightly further from Android than before the matrix.

The programs of both photo processors and of the filter over time still need the driver's template files,
which come from Android.

## Hardware limits

This section is from before the settings above and still holds for the other cameras.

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
