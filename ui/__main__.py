"""Entrypoint for `python -m ui` (chromeless desktop app by default; `--tk` for legacy tkinter)."""

import sys


def main() -> None:
    if "--tk" in sys.argv[1:]:
        from ui.app import run_app

        run_app()
    else:
        from ui.server import run_desktop_app

        run_desktop_app()


if __name__ == "__main__":
    main()
