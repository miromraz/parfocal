# Measured tables of Titan 170

Some numbers in `parfocal-pipeline::stock` describe the image processors of
the SM7125 itself, not a tuning. They were measured on a Galaxy A52 4G
(SM-A525F, kernel 7.4.0-sm7125-a52q-review33) on 2027-01-01 with

```sh
cargo build --release -p parfocal-pipeline --example titan170_tables
./titan170_tables
```

It needs access to the video nodes and `/dev/dma_heap`, the drivers
`qcom-icp-bps` and `qcom-icp-ipe`, and no other user of them. It makes its
own pictures and opens no camera. Run it on another Titan 170 phone and
compare.

|Value|How|Result|
|-|-|-|
|`LEVELS` in `stock/ife.rs`, where the global tone curve has its points|Flat patches with every raw value and the black levels 0 to 15 give every 14 bit level up to 16368. Six curves hold the bits of the number of each point as their ratios. A seventh with ratios of 0 and steep slopes shows the level from which each slope counts|Points 1 to 63 are exact, both ways agree. 0 and 16383 are the ends of the range, they cannot be seen|
|`gain_code` in `stock/anr/filter.rs`, the codes for the gain of a flatness threshold|Edges of 1 to 255 steps, filtered with the threshold 16 and each code, then with the thresholds 0 to 128 and no gain. The gain is the threshold that gives the same picture|Bits 3 and 4 are a gain of 1, 2, 4 or 1, bits 0 to 2 a part of 4, 2, 1, 1/2, 1/4, 1/8, 1/16 or 1. Bit 5 subtracts the part. All 64 codes fit this exactly. Of the fields for the five kernel sizes only the first and the last could be seen alone|
|`gaussian` in `stock/anr/filter.rs`, kernels for luma|The answer to a single bright pixel, for each of the 11 shifts and their values 0 to 3|Where each shift acts, in `PLACES`. Weights 1, 2, 4 and 8, the last for the first two shifts only. The hardware divides by the sum|

The program uses the photo processor (BPS) for the tone curve. The live one
(IFE) has the same points: 42 of them, from 529 up, were seen within 10 levels
in frames of the main sensor with its test pattern.

A gain that no code has becomes the nearest one, at most 9.1% away (44/16
becomes 48/16). So the scale is not rounded before. The widths of the
kernels, 0.55 to 0.75 of the radius, are not properties of the hardware:
with them, as much noise is left as with the kernels that Android uses.

## The filters for the focus

The driver copies 12 words for the focus into the live processor (IFE). Their
meaning was found on the same phone with the lens at rest: 26 sets of words,
and what the 25 windows of the focus counted with each.

- Words 0 to 4 are a filter along the rows, 5 to 9 one along the columns. On
  the same scene their edges follow those of the finished picture with a
  correlation of 0.74 and 0.93 in their own direction, 0.10 and 0.12 in the
  other.
- Each filter has ten signed numbers of 16 bits, where 16384 is 1, for two
  stages in a row: b0, b1, b2, then b2 of the second stage, a1, a2, then b0,
  b1, a1, a2 of the second. Each b alone with a 1 passes the picture as it is,
  half of it gives half the edges. With a second stage of zeros nothing is
  left. An a of one half makes the picture brighter, so the feedback is added.
- The last two words are the least edge for each filter. In the units of the
  sums it is a 16th of the number. Of the edges, 4%, 16% and 54% went away at
  100, 400 and 1600. Their mean was 173.

With that, `focus_filter` calculates a common band-pass. Its band has the
sharpest peak of five that were tried with the lens at seven places near the
focus. The least edge, 800, is 50 in the sums. This is the mean of the most
even window at an eighth of the light and the gain 16, which is nearly all noise.

Four searches with each filter by turns, against the filter that Android uses:

|Light|Lens at the end, ours|Android's|Height of the peak, ours|Android's|Frames, ours|Android's|
|-|-|-|-|-|-|-|
|Day|265 to 267|267 to 268|0.71|0.50|25|26|
|Day, other order|276 to 278|274 to 286|0.67|0.49|26|25|
|An eighth of it, gain 16|269 to 273|272 to 275|0.43|0.23|29|34|
|Lamp|272 to 275|273 to 276|0.67|0.48|26|27|
