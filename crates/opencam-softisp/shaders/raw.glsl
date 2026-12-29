// The meter uses only the first 64 bytes of the 128-byte push constant block.
layout(binding = 0, std430) readonly buffer Raw { uint packedRaw[]; };
layout(push_constant) uniform Params {
    uvec4 src;  // width, height, pitch, red parity
    uvec4 dst;  // width, height, pitch, format. For metering: step, window flag, 0, 0
    uvec4 crop; // left, top, width, height of the crop or metering window
    uvec4 black;
    vec3 gain;
    uint groupShift; // halve the output tile once or twice for large reductions
    vec4 red;   // matrix row, grid columns
    vec4 green; // matrix row, grid rows
    vec4 blue;
};

uint phase(uvec2 xy) {
    return ((xy.x & 1u) | ((xy.y & 1u) << 1)) ^ src.w;
}

uint byteAt(uint i) {
    return bitfieldExtract(packedRaw[i >> 2], int(i & 3u) * 8, 8);
}

uint raw10(uvec2 xy) {
    uint group = xy.y * src.z + (xy.x >> 2) * 5u;
    uint lane = xy.x & 3u;
    return (byteAt(group + lane) << 2) | ((byteAt(group + 4u) >> (2u * lane)) & 3u);
}
