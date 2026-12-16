#!/usr/bin/env python3
"""Compile the opt-in density kernel offline and verify its SPIR-V contract."""

import argparse
import ctypes as c
from pathlib import Path
import struct
import sys


SHADER = (
    Path(__file__).resolve().parents[2]
    / "crates/sculith-util/shaders/density_interpolation.comp"
)


def shaderc_compile(source, lib_name):
    lib = c.CDLL(lib_name)

    def bind(name, result, *arguments):
        fn = getattr(lib, "shaderc_" + name)
        fn.restype = result
        fn.argtypes = arguments
        return fn

    init = bind("compiler_initialize", c.c_void_p)
    release = bind("compiler_release", None, c.c_void_p)
    compile_source = bind(
        "compile_into_spv",
        c.c_void_p,
        c.c_void_p,
        c.c_char_p,
        c.c_size_t,
        c.c_int,
        c.c_char_p,
        c.c_char_p,
        c.c_void_p,
    )
    status = bind("result_get_compilation_status", c.c_int, c.c_void_p)
    errors = bind("result_get_error_message", c.c_char_p, c.c_void_p)
    data = bind("result_get_bytes", c.c_void_p, c.c_void_p)
    size = bind("result_get_length", c.c_size_t, c.c_void_p)
    result_release = bind("result_release", None, c.c_void_p)

    compiler = init()
    if not compiler:
        raise ValueError("could not initialize shaderc")
    try:
        # shaderc_compute_shader = 2; use default compiler options (no optimization).
        result = compile_source(compiler, source, len(source), 2, b"density.comp", b"main", None)
        if not result:
            raise ValueError("shaderc returned no compilation result")
        try:
            if status(result):
                raise ValueError(errors(result).decode("utf-8", errors="replace"))
            return c.string_at(data(result), size(result))
        finally:
            result_release(result)
    finally:
        release(compiler)


def verify_spirv(binary):
    if len(binary) < 20 or len(binary) % 4 != 0:
        raise ValueError("invalid SPIR-V length")
    words = struct.unpack(f"<{len(binary) // 4}I", binary)
    if words[0] != 0x07230203:
        raise ValueError("invalid SPIR-V magic")
    precise = set()
    arithmetic = set()
    binding = {}
    sets = {}
    member_offsets = {}
    pointer_pointees = {}
    push_pointer = None
    local_size = None
    cursor = 5
    while cursor < len(words):
        instruction = words[cursor]
        count, opcode = instruction >> 16, instruction & 0xFFFF
        if not count or cursor + count > len(words):
            raise ValueError("invalid SPIR-V instruction length")
        operands = words[cursor + 1 : cursor + count]
        if opcode == 16 and operands[1] == 17:  # OpExecutionMode, LocalSize
            local_size = operands[2:]
        if opcode == 32:  # OpTypePointer
            pointer_pointees[operands[0]] = operands[2]
        if opcode == 59 and operands[2] == 9:  # OpVariable, PushConstant
            push_pointer = operands[0]
        if opcode == 72 and operands[2] == 35:  # OpMemberDecorate, Offset
            layout, member, _, offset = operands
            member_offsets.setdefault(layout, {})[member] = offset
        if opcode == 71:  # OpDecorate
            target, annotation, *extra = operands
            if annotation == 42:  # NoContraction
                precise.add(target)
            if annotation == 33:  # Binding
                binding[target] = extra[0]
            if annotation == 34:  # DescriptorSet
                sets[target] = extra[0]
        if opcode in (129, 131, 133):  # OpFAdd, OpFSub, OpFMul
            arithmetic.add(operands[1])
        if opcode == 12 and operands[3] == 50:  # OpExtInst GLSL.std.450 Fma
            raise ValueError("shader contains fused multiply-add")
        cursor += count

    if local_size != (64, 1, 1):
        raise ValueError("unexpected compute workgroup size")
    if len(binding) != 2 or set(binding.values()) != {0, 1} or any(sets.get(k) != 0 for k in binding):
        raise ValueError("unexpected storage-buffer bindings")
    push_layout = member_offsets.get(pointer_pointees.get(push_pointer))
    if push_layout != {0: 0, 1: 4, 2: 8, 3: 12, 4: 16}:
        raise ValueError("unexpected push-constant word offsets")
    if not arithmetic or not arithmetic.issubset(precise):
        raise ValueError(f"floating arithmetic without NoContraction: {sorted(arithmetic - precise)}")
    return len(arithmetic)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="path for the verified .spv artifact")
    parser.add_argument("--shaderc", default="libshaderc.so.1", help="shaderc C shared library")
    args = parser.parse_args()
    try:
        binary = shaderc_compile(SHADER.read_bytes(), args.shaderc)
        checked_ops = verify_spirv(binary)
        args.output.write_bytes(binary)
        print(f"SPIR-V verified ({len(binary)} bytes, {checked_ops} non-contracting floating ops)")
    except (OSError, ValueError) as error:
        print(error, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
