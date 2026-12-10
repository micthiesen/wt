import unittest

from greet import greet


class GreetTest(unittest.TestCase):
    def test_capitalises(self):
        self.assertEqual(greet("ada"), "Hello, Ada!")


if __name__ == "__main__":
    unittest.main()
