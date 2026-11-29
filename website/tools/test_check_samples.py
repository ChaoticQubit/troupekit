"""Checks that check_samples.py matches a text block only when its lines keep
their order in the source, so a swapped header and separator fails.
Input: none; uses temporary files.
Output: "check samples tests ok" and exit 0, or an AssertionError."""
import pathlib
import sys
import tempfile

sys.path.insert(0, str(pathlib.Path(__file__).parent))
import check_samples


def main():
    """Runs every case."""
    with tempfile.TemporaryDirectory() as d:
        src = pathlib.Path(d) / "out.rs"
        src.write_text('println!("| name | score |");\nprintln!("|---|---|");\n')
        assert check_samples.found("text", "| name | score |\n|---|---|\n", [src])
        assert not check_samples.found("text", "|---|---|\n| name | score |\n", [src])
    assert check_samples.in_order(["a", "c"], ["xa", "b", "cx"])
    assert not check_samples.in_order(["c", "a"], ["xa", "b", "cx"])
    print("check samples tests ok")


if __name__ == "__main__":
    main()
