import struct

# @UTF (CRI UTF table) parser
class UTF:
    def __init__(self, data, base=0):
        self.data = data
        assert data[base:base+4] == b'@UTF', "not @UTF at %d: %r" % (base, data[base:base+4])
        # all big-endian
        self.base = base
        (self.table_size,) = struct.unpack_from('>I', data, base+4)
        self._parse()

    def _parse(self):
        d = self.data; base = self.base
        # Standard CRI @UTF header (after magic+size):
        # 0x08: u8 unk, u8 encoding, u16 rows_offset(rel to 0x08)...
        # Use the widely-used layout from vgmstream/utf_tab:
        off = base + 8
        self.encode_type = d[off+1]
        self.rows_offset = struct.unpack_from('>H', d, off+2)[0] + off
        self.string_offset = struct.unpack_from('>I', d, off+4)[0] + off
        self.data_offset = struct.unpack_from('>I', d, off+8)[0] + off
        self.name_offset = struct.unpack_from('>I', d, off+12)[0]
        self.column_count = struct.unpack_from('>H', d, off+16)[0]
        self.row_width = struct.unpack_from('>H', d, off+18)[0]
        self.row_count = struct.unpack_from('>I', d, off+20)[0]

        def getstr(o):
            end = d.index(b'\x00', o)
            return d[o:end].decode('utf-8','replace')

        self.table_name = getstr(self.string_offset + self.name_offset)

        # column schema
        self.columns = []  # (flags, name, type, const_value/offset)
        p = off + 24
        STORAGE_MASK = 0xf0
        STORAGE_NONE=0x00; STORAGE_ZERO=0x10; STORAGE_CONST=0x30; STORAGE_PERROW=0x50
        TYPE_MASK=0x0f
        typesizes = {0:1,1:1,2:2,3:2,4:4,5:4,6:8,7:8,8:4,9:8,0xa:0,0xb:8}
        # types: 0/1 u8/s8,2/3 u16/s16,4/5 u32/s32,6/7 u64/s64,8 float,9 double,0xa string,0xb data
        for i in range(self.column_count):
            flags = d[p]; p+=1
            name_off = struct.unpack_from('>I', d, p)[0]; p+=4
            name = getstr(self.string_offset + name_off)
            storage = flags & STORAGE_MASK
            typ = flags & TYPE_MASK
            const = None
            if storage == STORAGE_CONST:
                # constant value stored inline
                const, p = self._read_val(d, p, typ)
            self.columns.append({'flags':flags,'name':name,'storage':storage,'type':typ,'const':const})

    def _read_val(self, d, p, typ):
        fmt = {0:'>B',1:'>b',2:'>H',3:'>h',4:'>I',5:'>i',6:'>Q',7:'>q',8:'>f',9:'>d'}
        if typ in (0xa,): # string
            v = struct.unpack_from('>I', d, p)[0]; p+=4
            return ('STR', self.string_offset + v), p
        if typ == 0xb: # data
            o,sz = struct.unpack_from('>II', d, p); p+=8
            return ('DATA', self.data_offset+o, sz), p
        f = fmt[typ]
        v = struct.unpack_from(f, d, p)[0]; p += struct.calcsize(f)
        return v, p

    def get_cell(self, row, colname):
        d = self.data
        for ci,c in enumerate(self.columns):
            if c['name'] != colname: continue
            if c['storage'] == 0x10: return 0
            if c['storage'] == 0x30:
                v = c['const']
                return self._resolve(v)
            if c['storage'] == 0x50:
                # per row: compute offset
                p = self.rows_offset + row*self.row_width + self._row_col_offset(ci)
                val,_ = self._read_val(d, p, c['type'])
                return self._resolve(val)
            return None
        raise KeyError(colname)

    def _resolve(self, v):
        if isinstance(v, tuple):
            if v[0]=='STR':
                o=v[1]; end=self.data.index(b'\x00',o); return self.data[o:end].decode('utf-8','replace')
            if v[0]=='DATA':
                return self.data[v[1]:v[1]+v[2]]
        return v

    def _row_col_offset(self, target_ci):
        typesizes = {0:1,1:1,2:2,3:2,4:4,5:4,6:8,7:8,8:4,9:8,0xa:4,0xb:8}
        off=0
        for ci,c in enumerate(self.columns):
            if c['storage']!=0x50: continue
            if ci==target_ci: return off
            off += typesizes[c['type']]
        raise KeyError

    def colnames(self):
        return [c['name'] for c in self.columns]
