#!/bin/sh
set -eu
cd "$(dirname "$0")"
for shader in isp stats convert; do
    glslangValidator -V --target-env vulkan1.1 -o "$shader.spv" "$shader.comp"
    spirv-val --target-env vulkan1.1 "$shader.spv"
done
