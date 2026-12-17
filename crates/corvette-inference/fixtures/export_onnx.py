"""MIT Corvette marker: export the legacy filter bank to ONNX (not a build step).
Use the marker.py environment plus onnx==1.23.2. Import regenerates TFLite too.
"""
from hashlib import sha256
from pathlib import Path

import numpy as np
import onnx
from onnx import TensorProto, helper, numpy_helper
from onnx.reference import ReferenceEvaluator

from marker import weights

# Fold INT8 scales into FP32 weights; NCHW RGB samples are now in [0,1].
w = weights.transpose(0, 3, 1, 2).astype(np.float32) / 8
info = helper.make_tensor_value_info
graph = helper.make_graph([
    helper.make_node('Conv', ['rgb', 'weights'], ['filtered']),
    helper.make_node('Flatten', ['filtered'], ['matrix']),
    helper.make_node('Unsqueeze', ['matrix', 'axes'], ['head']),
], 'marker', [info('rgb', TensorProto.FLOAT, [1, 3, 8, 8])],
   [info('head', TensorProto.FLOAT, [1, 5, 1])],
   [numpy_helper.from_array(w, 'weights'), numpy_helper.from_array(np.array([2]), 'axes')])
model = helper.make_model(graph, ir_version=9, opset_imports=[helper.make_opsetid('', 18)])
onnx.checker.check_model(model)
ref = ReferenceEvaluator(model)
for x, y in [(1, 4), (6, 0), (0, 6), (None, None)]:
    rgb = np.zeros((1, 3, 8, 8), dtype=np.float32)
    if x is not None:
        rgb[0, 0, y:y+2, x:x+2] = 1
    result = ref.run(None, {'rgb': rgb})[0].flatten()
    np.testing.assert_array_equal(result, [x+1, y+1, 2, 2, 1] if x is not None else [0]*5)
blob = model.SerializeToString()
Path(__file__).with_name('marker.onnx').write_bytes(blob)
print(sha256(blob).hexdigest())

# Real, valid ONNX models that fail the detector contract at session creation.
for name, dtype, shape in [
    ('dynamic', TensorProto.FLOAT, [1, 3, 'h', 8]),
    ('channels', TensorProto.FLOAT, [1, 2, 8, 8]),
    ('dtype', TensorProto.INT32, [1, 3, 8, 8]),
    ('head', TensorProto.FLOAT, [1, 3, 8, 8]),
]:
    graph = helper.make_graph([helper.make_node('Identity', ['x'], ['y'])], name,
                              [info('x', dtype, shape)], [info('y', dtype, shape)])
    model.graph.CopyFrom(graph)
    onnx.checker.check_model(model)
    Path(__file__).with_name(name + '.onnx').write_bytes(model.SerializeToString())
