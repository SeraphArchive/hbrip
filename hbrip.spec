# -*- mode: python ; coding: utf-8 -*-
import os
from PyInstaller.utils.hooks import collect_dynamic_libs
from PyInstaller.utils.hooks import collect_submodules
from PyInstaller.utils.hooks import collect_all

datas = []
binaries = []
hiddenimports = []
binaries += collect_dynamic_libs('texture2ddecoder')
binaries += collect_dynamic_libs('etcpak')
binaries += collect_dynamic_libs('astc_encoder')
hiddenimports += collect_submodules('hbrip')
tmp_ret = collect_all('UnityPy', include_py_files=False)
datas += tmp_ret[0]; binaries += tmp_ret[1]; hiddenimports += tmp_ret[2]
tmp_ret = collect_all('Crypto', include_py_files=False,
                      filter_submodules=lambda name: not name.startswith('Crypto.SelfTest'),
                      exclude_datas=['**/SelfTest/**'])
datas += tmp_ret[0]; binaries += tmp_ret[1]; hiddenimports += tmp_ret[2]
# astc_encoder (UnityPy texture decode path) imports archspec, which reads its
# CPU JSON data at import time -> must be collected or every Texture2D/Sprite
# decode raises FileNotFoundError in the frozen exe.
tmp_ret = collect_all('archspec', include_py_files=False)
datas += tmp_ret[0]; binaries += tmp_ret[1]; hiddenimports += tmp_ret[2]
tmp_ret = collect_all('zhconv', include_py_files=False)
datas += tmp_ret[0]; binaries += tmp_ret[1]; hiddenimports += tmp_ret[2]
# master-data MemoryPack schema (a data file, not auto-collected) + brotli
# (MasterBin inner layer); without these, Excel/MasterBin -> JSON fails in the exe.
datas += [('hbrip/masterbin_schema.json', 'hbrip')]
binaries += collect_dynamic_libs('brotli')
hiddenimports += ['brotli', '_brotli']


a = Analysis(
    ['entry.py'],
    pathex=[],
    binaries=binaries,
    datas=datas,
    hiddenimports=hiddenimports,
    hookspath=[],
    hooksconfig={},
    runtime_hooks=[],
    excludes=['fmod_toolkit', 'pyfmodex', 'Crypto.SelfTest',
              'fsspec.conftest', 'fsspec.tests', 'pytest', '_pytest'],
    noarchive=False,
    optimize=0,
)
pyz = PYZ(a.pure)

exe = EXE(
    pyz,
    a.scripts,
    a.binaries,
    a.datas,
    [],
    name='hbrip',
    debug=False,
    bootloader_ignore_signals=False,
    strip=False,
    upx=os.environ.get('HBRIP_NO_UPX') != '1',
    upx_exclude=[],
    runtime_tmpdir=None,
    console=True,
    disable_windowed_traceback=False,
    argv_emulation=False,
    target_arch=None,
    codesign_identity=None,
    entitlements_file=None,
)
