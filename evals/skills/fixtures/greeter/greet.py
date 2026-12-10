"""Greeting helpers for the greeter CLI."""


def greet(name):
    """Return a greeting for name, with its first letter capitalised."""
    return "Hello, " + name[0].upper() + name[1:] + "!"
