import unittest

import formats


class FormatsTest(unittest.TestCase):
    def test_plain_contains_greeting(self):
        self.assertIn("Hello, Ada!", formats.plain("ada"))

    def test_boxed_contains_greeting(self):
        self.assertIn("Hello, Ada!", formats.boxed("ada"))

    def test_banner_contains_greeting(self):
        self.assertIn("Hello, Ada!", formats.banner("ada"))

    def test_bulleted_contains_greeting(self):
        self.assertIn("Hello, Ada!", formats.bulleted("ada"))

    def test_numbered_contains_greeting(self):
        self.assertIn("Hello, Ada!", formats.numbered("ada"))

    def test_quoted_contains_greeting(self):
        self.assertIn("Hello, Ada!", formats.quoted("ada"))

    def test_framed_contains_greeting(self):
        self.assertIn("Hello, Ada!", formats.framed("ada"))

    def test_padded_contains_greeting(self):
        self.assertIn("Hello, Ada!", formats.padded("ada"))

