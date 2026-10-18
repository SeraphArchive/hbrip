import multiprocessing
import sys

from hbrip.cli import main

if __name__ == "__main__":
    multiprocessing.freeze_support()
    if sys.argv[1:] == ["--self-check"]:
        # Frozen-build check: native texture dependencies and schema data must load.
        from hbrip import config, masterbin
        from UnityPy.export import Texture2DConverter
        from PIL import Image
        import texture2ddecoder
        import zhconv
        assert masterbin._schema()["classes"]
        pixels = texture2ddecoder.decode_bc1(bytes(8), 4, 4)
        assert Image.frombytes("RGBA", (4, 4), pixels).size == (4, 4)
        assert zhconv.convert("後", "zh-cn") == "后"
        print("Frozen dependencies and MasterBin schema loaded.")
        sys.exit(0)
    sys.exit(main())
