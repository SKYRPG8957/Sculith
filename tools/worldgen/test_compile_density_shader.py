import ctypes.util
import unittest

from compile_density_shader import SHADER, shaderc_compile, verify_spirv


class DensityShaderTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.library = ctypes.util.find_library("shaderc")
        if not cls.library:
            raise unittest.SkipTest("offline shaderc library not installed")
        cls.source = SHADER.read_bytes()

    def test_real_compute_shader_compiles_and_preserves_precise_ops(self):
        self.assertGreater(verify_spirv(shaderc_compile(self.source, self.library)), 0)

    def test_non_precise_shader_is_rejected_after_successful_compile(self):
        shader = self.source.replace(b"precise float", b"float")
        binary = shaderc_compile(shader, self.library)
        with self.assertRaisesRegex(ValueError, "without NoContraction"):
            verify_spirv(binary)

    def test_incorrect_binding_is_rejected_after_successful_compile(self):
        shader = self.source.replace(b"binding = 1", b"binding = 2")
        binary = shaderc_compile(shader, self.library)
        with self.assertRaisesRegex(ValueError, "storage-buffer bindings"):
            verify_spirv(binary)


if __name__ == "__main__":
    unittest.main()
