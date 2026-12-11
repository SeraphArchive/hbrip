from hbrip_worker.luadeobf import deobfuscate

SRC = '''ROUTINE()
local o=Adv.characterAsync("AMizuhara")
local Yd953=Adv.loadBGAsync("Background/31DRoom/31DRoom_Noon")
local bpNymDj=Adv.loadImageAsync("Still/AC34/Still_AC34_03_00_00_001","ForegroundStill")
Adv.show(o,0.3)Adv.moveLayer(Yd953,"BG")
Adv.talk(o,"Go to Hell…。","VC_x")
'''


def test_renames_traceable_locals():
    out, mp = deobfuscate(SRC)
    assert "char_AMizuhara" in out
    assert mp["o"] == "char_AMizuhara" and mp["Yd953"] == "bg_31DRoom_Noon"
    assert "bg_31DRoom_Noon" in out
    assert "still_AC34_03_00_00_001" in out or "img_Still_AC34_03_00_00_001" in out
    # original minified names gone as identifiers
    assert "local o=" not in out and "Yd953" not in out
    # CRITICAL: string literals (dialogue/voice ids) are untouched
    assert 'Adv.talk(char_AMizuhara,"Go to Hell…。","VC_x")' in out


def test_idempotent_and_safe_on_no_locals():
    text, mp = deobfuscate("print('hello o world')")
    assert text.strip() == "print('hello o world')" and mp == {}
