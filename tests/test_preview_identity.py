"""Preview selection must respect the requested address and owner."""
from pathlib import Path
import runpy
from types import SimpleNamespace as NS


def test_preview_identity():
    worker = Path(__file__).resolve().parents[1] / "worker/hbrip_worker/worker.py"
    select = runpy.run_path(str(worker))["_find_target_objects"]

    def sprite(cab):
        return NS(assets_file=NS(name=cab), type=NS(name="Sprite"), path_id=17,
                  peek_name=lambda: "A")

    icon, dependency = sprite("main"), sprite("dep")
    env = NS(objects=[dependency, icon])
    paths = {("main", 17): "Assets/icon.png", ("dep", 17): "Assets/dep.png"}

    def find(key=None, obj=None):
        return select(env, paths, key, obj, target_cabs={"main"})

    assert find("Assets/icon.png[A]") == [icon]
    assert find("Assets/icon.png[B]") == []
    assert find("Assets/missing.png") == []
    assert find("icon.png") == []
    assert find("Assets/dep.png") == []
    assert find(obj={"serialized_file": "dep", "path_id": "17"}) == []
    assert find(obj={"serialized_file": "main", "path_id": "17"}) == [icon]
    assert find() == [icon]
