"""greeter: print a greeting. Usage: python3 cli.py [--name NAME]"""
import argparse

from greet import greet


def main(argv=None):
    parser = argparse.ArgumentParser()
    parser.add_argument("--name", default="world")
    args = parser.parse_args(argv)
    print(greet(args.name))


if __name__ == "__main__":
    main()
