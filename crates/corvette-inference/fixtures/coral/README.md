# Offline CPU detector fixtures

- `mobilenet.tflite` is a **modified** [Coral SSD MobileNet v1 COCO quantized no-NMS model](https://github.com/google-coral/test_data/blob/104342d2d3480b3e66203073dac24f4e2dbb4c41/ssd_mobilenet_v1_coco_quant_no_nms.tflite).
  `export.py` checks the upstream SHA-256, keeps the trained convolutions
  and exposes six pairs of box and class predictors instead of running
  postprocessing. It leaves the constant anchor buffer in place. The
  [90-slot label table](https://github.com/google-coral/test_data/blob/104342d2d3480b3e66203073dac24f4e2dbb4c41/coco_labels.txt)
  is unchanged, including the unused `n/a` slots. See [Apache 2.0](LICENSE).
- `hopper.rgb` is the [U.S. Navy portrait of Grace Hopper via TensorFlow](https://github.com/tensorflow/tensorflow/blob/v2.19.0/tensorflow/examples/label_image/data/grace_hopper.jpg),
  converted with Pillow 13.0.0 using
  `Image.open(path).convert('RGB').resize((300, 300), Image.Resampling.BICUBIC).tobytes()`.
  SHA-256 of the raw RGB: `894aaed460b32cd2524849ea7006f3225d8f3738a980b4383b2813bf8c6426c5`.

To reproduce the model in a scratch directory, use the Python packages pinned
in the [exporter](export.py) and run `python /path/to/export.py /path/to/ssd_mobilenet_v1_coco_quant_no_nms.tflite`.
Expected SHA-256: `138a58d0bf37fa48f86669c0978f8b60fdd465942bbd17faf9ff750f75a1c432`.
The original graph and the modified graph are **not** interchangeable.
See [reference procedure](../../../../README.md#raw-ssd-outputs) for the
original graph. The Rust tests need neither Python nor a download.
