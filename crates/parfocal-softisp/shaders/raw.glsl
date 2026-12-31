// The meter uses only the first 64 bytes of the 128-byte push constant block.
layout(binding = 0, std430) readonly buffer Raw { uint packedRaw[]; };
layout(push_constant) uniform Params {
    uvec4 src;  // width, height, pitch, packing << 3 | mono << 2 | red parity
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
    return ((xy.x & 1u) | ((xy.y & 1u) << 1)) ^ (src.w & 3u);
}

uint byteAt(uint i) {
    return bitfieldExtract(packedRaw[i >> 2], int(i & 3u) * 8, 8);
}

#ifndef NV12_INPUT
layout(constant_id = 1) const uint sensorFormat = 0u; // packing << 1 | mono
const uint packing = sensorFormat >> 1;
bool mono() { return (sensorFormat & 1u) != 0u; }

uint white() {
    return packing == 1u ? 255u : (packing == 2u || packing == 4u ? 4095u : 1023u);
}

uint sampleAt(uvec2 xy) {
    uint row = xy.y * src.z;
    if (packing == 1u) return byteAt(row + xy.x);
    if (packing == 2u) {
        uint pair = row + (xy.x >> 1) * 3u;
        uint lane = xy.x & 1u;
        return (byteAt(pair + lane) << 4) | ((byteAt(pair + 2u) >> (4u * lane)) & 15u);
    }
    if (packing >= 3u) {
        uint i = row + xy.x * 2u;
        return (byteAt(i) | (byteAt(i + 1u) << 8)) & white();
    }
    uint group = xy.y * src.z + (xy.x >> 2) * 5u;
    uint lane = xy.x & 3u;
    return (byteAt(group + lane) << 2) | ((byteAt(group + 4u) >> (2u * lane)) & 3u);
}
#endif
