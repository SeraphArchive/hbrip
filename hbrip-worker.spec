# -*- mode: python ; coding: utf-8 -*-
"""Directory-based (onedir) PyInstaller spec for the standalone UnityPy Worker component."""
import os
from PyInstaller.utils.hooks import collect_all, collect_dynamic_libs, collect_submodules

datas = []
binaries = []
hiddenimports = []
binaries += collect_dynamic_libs('texture2ddecoder')
binaries += collect_dynamic_libs('etcpak')
binaries += collect_dynamic_libs('astc_encoder')
hiddenimports += collect_submodules('hbrip')
hiddenimports += collect_submodules('backends.unitypy')
tmp_ret = collect_all('UnityPy', include_py_files=False)
datas += tmp_ret[0]; binaries += tmp_ret[1]; hiddenimports += tmp_ret[2]
tmp_ret = collect_all(
    'Crypto',
    include_py_files=False,
    filter_submodules=lambda name: not name.startswith('Crypto.SelfTest'),
    exclude_datas=['**/SelfTest/**'],
)
datas += tmp_ret[0]; binaries += tmp_ret[1]; hiddenimports += tmp_ret[2]
tmp_ret = collect_all('archspec', include_py_files=False)
datas += tmp_ret[0]; binaries += tmp_ret[1]; hiddenimports += tmp_ret[2]
tmp_ret = collect_all('zhconv', include_py_files=False)
datas += tmp_ret[0]; binaries += tmp_ret[1]; hiddenimports += tmp_ret[2]
datas += [('hbrip/masterbin_schema.json', 'hbrip')]
binaries += collect_dynamic_libs('brotli')
hiddenimports += ['brotli', '_brotli']

a = Analysis(
    ['backends/unitypy/worker_entry.py'],
    pathex=['.'],
    binaries=binaries,
    datas=datas,
    hiddenimports=hiddenimports,
    hookspath=[],
    hooksconfig={},
    runtime_hooks=[],
    excludes=[
        'fmod_toolkit',
        'pyfmodex',
        'Crypto.SelfTest',
        'fsspec.conftest',
        'fsspec.tests',
        'pytest',
        '_pytest',
    ],
    noarchive=False,
    optimize=0,
)
pyz = PYZ(a.pure)

exe = EXE(
    pyz,
    a.scripts,
    [],
    exclude_binaries=True,
    name='hbrip-unitypy-worker',
    debug=False,
    bootloader_ignore_signals=False,
    strip=False,
    upx=os.environ.get('HBRIP_NO_UPX') != '1',
    console=True,
    disable_windowed_traceback=False,
    argv_emulation=False,
)

coll = COLLECT(
    exe,
    a.binaries,
    a.datas,
    strip=False,
    upx=os.environ.get('HBRIP_NO_UPX') != '1',
    upx_exclude=[],
    name='hbrip-unitypy-worker',
)
