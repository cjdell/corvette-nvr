"""Regenerate the MIT-licensed Corvette INT8 marker detector; not a build step.
Python 3.12: ai-edge-litert==2.5.0 flatbuffers==26.12.11 numpy==2.5.5
"""
from hashlib import sha256
from pathlib import Path

import flatbuffers
import numpy as np
from ai_edge_litert import schema_py_generated as t
from ai_edge_litert.interpreter import Interpreter, OpResolverType


def tensor(name, shape, scale, buffer=0, dtype=t.TensorType.INT8):
    x = t.TensorT()
    x.name, x.shape, x.type, x.buffer = name, shape, dtype, buffer
    x.quantization = t.QuantizationParametersT()
    x.quantization.scale = [scale]
    x.quantization.zeroPoint = [0]
    return x


# One spatial-moment filter bank for a single red 2x2 marker on black.
# Four unit pixels: sum((2*x+1)/8) is their mean pixel-centre x.
weights = np.zeros((5, 8, 8, 3), dtype=np.int8)
for y, x in np.ndindex(8, 8):
    weights[:, y, x, 0] = [2*x+1, 2*y+1, 4, 4, 2]
    weights[:, y, x, 1] = -weights[:, y, x, 0]

model = t.ModelT()
model.version = 3
model.description = 'Corvette synthetic marker detector (MIT)'
model.buffers = [t.BufferT() for _ in range(3)]
model.buffers[1].data = weights.view(np.uint8).flatten()
model.buffers[2].data = np.zeros(20, dtype=np.uint8)
code = t.OperatorCodeT()
code.deprecatedBuiltinCode = code.builtinCode = t.BuiltinOperator.CONV_2D
code.version = 3
model.operatorCodes = [code]
conv = t.OperatorT()
conv.inputs, conv.outputs = [0, 1, 2], [3]
conv.builtinOptionsType = t.BuiltinOptions.Conv2DOptions
conv.builtinOptions = t.Conv2DOptionsT()
conv.builtinOptions.padding = t.Padding.VALID
conv.builtinOptions.strideW = conv.builtinOptions.strideH = 1
graph = t.SubGraphT()
graph.name = 'main'
graph.inputs, graph.outputs = [0], [3]
graph.operators = [conv]
graph.tensors = [tensor('rgb', [1, 8, 8, 3], 1/64),
                 tensor('weights', list(weights.shape), 1/8, 1),
                 tensor('bias', [5], 1/512, 2, t.TensorType.INT32),
                 tensor('cxcywh_score', [1, 1, 1, 5], 1/16)]
model.subgraphs = [graph]
builder = flatbuffers.Builder(2048)
builder.Finish(model.Pack(builder), file_identifier=b'TFL3')
blob = bytes(builder.Output())
ref = Interpreter(model_content=blob, experimental_op_resolver_type=OpResolverType.BUILTIN_REF)
ref.allocate_tensors()
for x, y in [(1, 4), (6, 0), (0, 6), (None, None)]:
    rgb = np.zeros((1, 8, 8, 3), dtype=np.int8)
    if x is not None:
        rgb[0, y:y+2, x:x+2, 0] = 64
    ref.set_tensor(0, rgb)
    ref.invoke()
    result = ref.get_tensor(3).flatten() / 16
    print((x, y), result)
    np.testing.assert_array_equal(result, [x+1, y+1, 2, 2, 1] if x is not None else [0]*5)
Path(__file__).with_suffix('.tflite').write_bytes(blob)
print(sha256(blob).hexdigest())
