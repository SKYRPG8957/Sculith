import copy
import unittest

from PIL import Image

from entity_lod_assets import generate


def cube(x, size):
    return {"origin":[x, 0, -2], "size":size, "uv":{
        side:{"uv":[0,0], "uv_size":[8,8]} for side in
        ("north","south","east","west","up","down")}}


def fixture():
    raw={"format_version":"1.12.0","minecraft:geometry":[
        {"description":{"identifier":"geometry.fixture","texture_width":8,"texture_height":8},
         "bones":[{"name":"root","cubes":[cube(-4,[8,16,8]),cube(5,[1,4,1]),cube(-6,[1,3,1])]}]}]}
    return raw, Image.new("RGBA",(8,8),(200,40,25,255))


class EntityLodAssetsTest(unittest.TestCase):
    def test_bakes_four_nonempty_sprites_and_two_billboards(self):
        full, tex = fixture()
        original = copy.deepcopy(full)
        model, simple, far, atlas, entity, controller = generate(full, tex, "sculith:demo", 1, 32)
        self.assertEqual(full, original)
        self.assertEqual(len(model["minecraft:geometry"][0]["bones"][0]["cubes"]), 3)
        simple_cubes = simple["minecraft:geometry"][0]["bones"][0]["cubes"]
        self.assertEqual(simple_cubes, [original["minecraft:geometry"][0]["bones"][0]["cubes"][0]])
        cards=far["minecraft:geometry"][0]["bones"][0]["cubes"]
        self.assertEqual(len(cards),2)
        self.assertEqual(set().union(*(c["uv"] for c in cards)),{"north","south","east","west"})
        self.assertEqual(atlas.size,(128,32))
        for i in range(4):
            section=atlas.crop((32*i,0,32*(i+1),32))
            self.assertIsNotNone(section.getbbox())
            self.assertIn((200,40,25,255), {c for _,c in section.getcolors()})
        self.assertIn((0,0,0,0), {c for _,c in atlas.getcolors()})
        d=entity["minecraft:client_entity"]["description"]
        self.assertEqual(d["identifier"],"sculith:demo")
        self.assertEqual(len(d["geometry"]),3)
        rendered=controller["render_controllers"]["controller.render.sculith_lod"]
        self.assertIn("query.distance_from_camera",rendered["geometry"])
        self.assertIn("query.client_max_render_distance",rendered["geometry"])
        self.assertIn("query.client_max_render_distance",rendered["textures"][0])
        self.assertIn("< 0.25",rendered["geometry"])
        self.assertIn("< 0.5",rendered["geometry"])

    def test_rejects_unsupported_transforms_and_unsafe_ids(self):
        full, tex = fixture()
        with self.assertRaises(ValueError):
            generate(full, tex, "sculith:../demo", 1, 32)
        full["minecraft:geometry"][0]["bones"][0]["rotation"]=[0,90,0]
        with self.assertRaises(ValueError):
            generate(full, tex, "sculith:demo", 1, 32)

    def test_rejects_uv_outside_atlas(self):
        full, tex = fixture()
        full["minecraft:geometry"][0]["bones"][0]["cubes"][0]["uv"]["north"]["uv"]=[8,8]
        with self.assertRaises(ValueError):
            generate(full, tex, "sculith:demo", 1, 32)
