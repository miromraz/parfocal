# Files for the photo and video processors of the Galaxy A52

The kernel driver of the two picture processors in the Snapdragon 720G (BPS and IPE) loads one file for each
size and kind of job, `/lib/firmware/qcom/sm7125/a52q-bps-*.bin` and `a52q-ipe-*.bin`. parfocal makes them. The Debian
package does it when it is installed on the phone, otherwise run:

    sudo parfocal-ctl processor-files /lib/firmware/qcom/sm7125

The driver looks for them at the next picture. Files that exist stay as they are. To replace them, delete the old ones
first and restart the phone afterwards, because the driver keeps what it has loaded.

Without them the GPU makes the pictures of the viewfinder and videos, and photos by the processors fail. The kernel log
then has a line like `Direct firmware load for qcom/sm7125/a52q-ipe-video.bin failed`.

## What is in them

The processors work in upright columns, because their line memories are shorter than a picture. A file says what every
module reads, drops and hands on in each column, the position of the scalers, and which modules run. parfocal
calculates this from the size. The settings for noise, sharpness, tones and colours are neutral in the files. The
driver replaces them for every picture with what parfocal sends from its tuning.

With parfocal's own tuning, photos in all six sizes and video in all nine sizes that need no scaling are equal to the
last bit to those with files from recordings of Android (1 January 2027, recorded raw pictures). Photos that the IPE
enlarges to 64 or 32 megapixels are cut into other columns. They differ by at most 2 brightness levels of 255.

## What is missing

- The firmware of the small processor that runs both. It is signed by the manufacturer and has to come from your phone:
  copy `firmware/CAMERA_ICP.elf` from Android's partition `vendor` to `/lib/firmware/qcom/sm7125/`.
- With [Android's tuning](stock-tuning.md), live pictures in little light search a second time for what has moved. The
  processor takes the threshold of that search from the file and not from the tuning. Ours is 50. On
  computed moving pictures with three strengths of noise, all values from 10 to 200 did equally well, and 0 left 2 %
  more error. With 50, live pictures at gains of 30
  and 90 differ from those with files from Android by a mean of up to 1.3 levels of 255 at 1440x1080 and up to 0.05 in
  larger sizes. With the tuning's own number in the files, live pictures are equal to those with files from Android, to
  the last bit in nine sizes and within 1 level at 3840x2176 on the front camera. Parfocal's own settings never use
  that search.
- Files for merging several photos in these processors (`bps-mfnr`, `bps-merged`, `ipe-mfnr`). parfocal uses them only
  with [Android's tuning](stock-tuning.md) and a helper program that is not published.
- Two constants are the same in every size, but nobody knows yet exactly what they mean: the weights of the filter that
  makes the smaller copies, and a few margins at the start of each table.
