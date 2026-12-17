"""Leaner TensorRT calls for Ditto's render path (runs in Ditto's venv).

Ditto's TRTWrapper frees and allocates every device buffer on each call and copies through the
default stream: cudaFree waits for the whole GPU, so its stage threads run one after another
(measured: GPU 0-95% busy at 167 W, 38 ms a frame). Here each engine gets its buffers once, its own
non-blocking stream and pinned host memory, and tensors that feed another engine stay on the GPU.
"""
import ctypes

import numpy as np
import tensorrt as trt
from cuda import cudart


def _check(result):
    err, *rest = result if isinstance(result, tuple) else (result,)
    if err != cudart.cudaError_t.cudaSuccess:
        raise RuntimeError(f"CUDA error {cudart.cudaGetErrorName(err)[1]}")
    return rest[0] if len(rest) == 1 else rest


def _pinned(shape, dtype):
    nbytes = int(np.prod(shape)) * np.dtype(dtype).itemsize
    ptr = _check(cudart.cudaMallocHost(nbytes))
    buf = (ctypes.c_byte * nbytes).from_address(ptr)
    return np.frombuffer(buf, dtype=dtype).reshape(shape), ptr


class DeviceBuffer:
    def __init__(self, nbytes):
        self.nbytes = nbytes
        self.ptr = _check(cudart.cudaMalloc(nbytes))


class Engine:
    """One TensorRT engine (static shapes) with its own context and stream."""

    def __init__(self, engine, context=None):
        self.engine = engine
        self.context = context if context is not None else engine.create_execution_context()
        self.stream = _check(cudart.cudaStreamCreateWithFlags(cudart.cudaStreamNonBlocking))
        self.names = [engine.get_tensor_name(i) for i in range(engine.num_io_tensors)]
        self.shape, self.dtype, self.device, self.host = {}, {}, {}, {}
        for name in self.names:
            shape = tuple(engine.get_tensor_shape(name))
            if -1 in shape:
                raise ValueError(f"{name}: dynamic shape {shape} not supported")
            dtype = np.dtype(trt.nptype(engine.get_tensor_dtype(name)))
            self.shape[name], self.dtype[name] = shape, dtype
            self.device[name] = DeviceBuffer(int(np.prod(shape)) * dtype.itemsize)
            self.host[name] = _pinned(shape, dtype)[0]

    def is_input(self, name):
        return self.engine.get_tensor_mode(name) == trt.TensorIOMode.INPUT

    def run(self, inputs, outputs=(), out_device=None):
        """inputs: name -> numpy array (copied in) or DeviceBuffer (read in place).
        outputs: names copied back to the host and returned (copies).
        out_device: name -> DeviceBuffer to write that output into instead of the engine's own."""
        out_device = out_device or {}
        for name in self.names:
            if self.is_input(name):
                value = inputs[name]
                if isinstance(value, DeviceBuffer):
                    self.context.set_tensor_address(name, value.ptr)
                    continue
                np.copyto(self.host[name], np.asarray(value).reshape(self.shape[name]), casting="same_kind")
                buf = self.device[name]
                _check(cudart.cudaMemcpyAsync(buf.ptr, self.host[name].ctypes.data, buf.nbytes,
                                              cudart.cudaMemcpyKind.cudaMemcpyHostToDevice, self.stream))
                self.context.set_tensor_address(name, buf.ptr)
            else:
                self.context.set_tensor_address(name, out_device.get(name, self.device[name]).ptr)
        if not self.context.execute_async_v3(self.stream):
            raise RuntimeError("TensorRT execute failed")
        for name in outputs:
            buf = out_device.get(name, self.device[name])
            _check(cudart.cudaMemcpyAsync(self.host[name].ctypes.data, buf.ptr, buf.nbytes,
                                          cudart.cudaMemcpyKind.cudaMemcpyDeviceToHost, self.stream))
        _check(cudart.cudaStreamSynchronize(self.stream))
        return {name: self.host[name].copy() for name in outputs}

    def new_buffer(self, name):
        """A device buffer the size of tensor `name` (for out_device / inputs)."""
        return DeviceBuffer(int(np.prod(self.shape[name])) * self.dtype[name].itemsize)


class FastStitch:
    """Drop-in for Ditto's StitchNetwork (motion_stitch.stitch_net)."""

    def __init__(self, engine):
        self.engine = engine

    def __call__(self, kp_source, kp_driving):
        return self.engine.run({"kp_source": kp_source, "kp_driving": kp_driving}, ["out"])["out"]
