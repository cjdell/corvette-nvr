#!/usr/bin/env python3
"""Provision only the pinned CPU shared library for offline Rust tests."""
import hashlib
import io
import platform
import sys
import urllib.request
import zipfile
from pathlib import Path

# PyPI onnxruntime 1.31.0 wheels. Never import the Python bindings.
BUILDS = {
    ('Linux', 'x86_64'): (
        '6c/44/1e9e762b95b7da0a8424913a1ed7c38cdaf88624a3c41ddba24ebac88bc9',
        'manylinux_2_28_x86_64', '5e129d6c56abd53e659cb70f00a108d6824086470ff99c2e47a82e5786563db3'),
    ('Linux', 'aarch64'): (
        '53/1a/561b43ca1536d9e81d1785bb8a1a260a9e314ef6d04976ba0411c652bda1',
        'manylinux_2_28_aarch64', '35758d7606d578ec5b9d65f6e8a1f488013194c3f6097038a3223cb26d35ef9a'),
    ('Darwin', 'arm64'): (
        'b3/bd/2ac094311163b803e3626c3937461d6900934bd56cca7601f6150ff860c3',
        'macosx_14_0_arm64', 'aaab9b3af536b06ca27ab5e35e3d429c97457ce76cf298af103f687e8b9975c0'),
}
key = (platform.system(), platform.machine())
if key not in BUILDS:
    sys.exit('Set ORT_DYLIB_PATH to an absolute path to a trusted ONNX Runtime 1.31 library')
prefix, tag, digest = BUILDS[key]
url = f'https://files.pythonhosted.org/packages/{prefix}/onnxruntime-1.31.0-cp312-cp312-{tag}.whl'
with urllib.request.urlopen(url, timeout=60) as response:
    data = response.read()
if hashlib.sha256(data).hexdigest() != digest:
    sys.exit('ONNX Runtime wheel digest mismatch')
name = 'libonnxruntime.1.31.0.dylib' if key[0] == 'Darwin' else 'libonnxruntime.so.1.31.0'
path = Path(__file__).resolve().parents[1] / 'target' / 'ort-test' / name
path.parent.mkdir(parents=True, exist_ok=True)
with zipfile.ZipFile(io.BytesIO(data)) as wheel:
    path.write_bytes(wheel.read('onnxruntime/capi/' + name))
print(path)
