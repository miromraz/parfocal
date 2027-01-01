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
