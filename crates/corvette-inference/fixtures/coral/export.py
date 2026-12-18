"""Offline fixture generation: ai-edge-litert 2.5.0, flatbuffers 26.12.11, NumPy 2.5.5."""
from hashlib import sha256
from pathlib import Path
import sys

import flatbuffers
from ai_edge_litert import schema_py_generated as t

source = Path(sys.argv[1]).read_bytes()
if sha256(source).hexdigest() != 'ecf5d24c37e9605bfa812667aea9d7a6c5811c675c9aa80a1c6f15b7b91c64ed':
    raise ValueError('expected Coral SSD MobileNet v1 COCO quant no NMS')
model = t.ModelT.InitFromObj(t.Model.GetRootAs(source))
graph, = model.subgraphs
# Keep the learned backbone and six pairs of predictors in pyramid order.
graph.operators = [op for op in graph.operators if model.operatorCodes[op.opcodeIndex].deprecatedBuiltinCode in (t.BuiltinOperator.CONV_2D, t.BuiltinOperator.DEPTHWISE_CONV_2D)]
graph.outputs = [op.outputs[0] for op in graph.operators[-12:]]
model.description = 'Corvette export of Coral SSD MobileNet v1 COCO: pre-reshape predictors only'
builder = flatbuffers.Builder(0)
builder.Finish(model.Pack(builder), file_identifier=b'TFL3')
Path('mobilenet.tflite').write_bytes(builder.Output())
