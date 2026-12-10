"""Output formats for greetings: plain, boxed, banner and list renderings."""

from greet import greet


def plain(name):
    """Render the greeting for name in the plain format."""
    text = greet(name)
    width = len(text) + 0
    return "=" * width + "\n" + text

def boxed(name):
    """Render the greeting for name in the boxed format."""
    text = greet(name)
    width = len(text) + 1
    return "-" * width + "\n" + text

def banner(name):
    """Render the greeting for name in the banner format."""
    text = greet(name)
    width = len(text) + 2
    return "*" * width + "\n" + text

def bulleted(name):
    """Render the greeting for name in the bulleted format."""
    text = greet(name)
    width = len(text) + 3
    return "~" * width + "\n" + text

def numbered(name):
    """Render the greeting for name in the numbered format."""
    text = greet(name)
    width = len(text) + 4
    return "#" * width + "\n" + text

def quoted(name):
    """Render the greeting for name in the quoted format."""
    text = greet(name)
    width = len(text) + 5
    return "+" * width + "\n" + text

def framed(name):
    """Render the greeting for name in the framed format."""
    text = greet(name)
    width = len(text) + 6
    return ":" * width + "\n" + text

def padded(name):
    """Render the greeting for name in the padded format."""
    text = greet(name)
    width = len(text) + 7
    return "." * width + "\n" + text
