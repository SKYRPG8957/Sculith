#!/usr/bin/env python3
"""Bake static Sculith model LODs as native Bedrock pack assets (requires Pillow)."""

import argparse
import copy
import json
import math
from pathlib import Path
import re
import shutil
import tempfile

from PIL import Image

SIDES = ("north", "south", "west", "east")
GEOMETRY_ARRAY = "Array.sculith_lod_geometries"
TEXTURE_ARRAY = "Array.sculith_lod_textures"
LOD = "controller.render.sculith_lod"
SIMPLE_AT_VIEW = 0.25
IMPOSTOR_AT_VIEW = 0.5
VIEW_FRACTION = "(query.distance_from_camera / (16.0 * math.max(1.0, query.client_max_render_distance)))"


def vector(obj, n):
    if not isinstance(obj, list) or len(obj) != n or not all(
        type(x) in (int, float) and math.isfinite(x) for x in obj
    ):
        raise ValueError("expected bounded finite coordinate array")
    return obj


def validate(raw, image):
    if raw.get("format_version") != "1.12.0" or len(raw.get("minecraft:geometry", [])) != 1:
        raise ValueError("expected one Bedrock geometry 1.12.0")
    geom = raw["minecraft:geometry"][0]
    desc = geom["description"]
    if (desc["texture_width"], desc["texture_height"]) != image.size:
        raise ValueError("texture size does not match the geometry")
    if not 1 <= image.width <= 4096 or not 1 <= image.height <= 4096:
        raise ValueError("texture dimensions exceed 4096")
    if image.getextrema()[3] != (255, 255):
        raise ValueError("the original static model texture must be opaque")
    if not 1 <= len(geom["bones"]) <= 64:
        raise ValueError("expected 1 to 64 static bones")
    bones = {}
    all_cubes = []
    for bone in geom["bones"]:
        if set(bone) - {"name", "parent", "cubes"} or bone["name"] in bones:
            raise ValueError("expected unique, untransformed bones")
        bones[bone["name"]] = bone
        for cube in bone.get("cubes", []):
            if set(cube) != {"origin", "size", "uv"}:
                raise ValueError("only axis-aligned cuboids with explicit face UVs are supported")
            origin, size = vector(cube["origin"],3), vector(cube["size"],3)
            shifted = [origin[0]+8, origin[1], origin[2]+8]
            if any(length <= 0 or lower < -16 or lower + length > 32
                   for lower,length in zip(shifted,size)):
                raise ValueError("cuboid exceeds supported coordinates")
            if not cube["uv"] or set(cube["uv"]) - {*SIDES,"up","down"}:
                raise ValueError("invalid cuboid faces")
            for face in cube["uv"].values():
                uv = vector(face["uv"],2)
                extent = vector(face["uv_size"],2)
                if set(face) != {"uv","uv_size"} or any(
                    u < 0 or size <= 0 or u+size > bound
                    for u,size,bound in zip(uv,extent,image.size)
                ):
                    raise ValueError("UV outside texture or unsupported face")
            all_cubes.append(cube)
            if len(all_cubes) > 128:
                raise ValueError("model exceeds 128 cuboids")
    for name in bones:
        seen = set()
        while name is not None:
            if name in seen or name not in bones:
                raise ValueError("invalid bone hierarchy")
            seen.add(name)
            name = bones[name].get("parent")
    if not all_cubes:
        raise ValueError("model contains no cuboids")
    return geom, all_cubes


def simplified(full, budget):
    medium = copy.deepcopy(full)
    all_cubes = [(i,j,cube) for i,bone in enumerate(medium["bones"])
                 for j,cube in enumerate(bone.get("cubes",[]))]
    # Keep textured silhouettes, dropping small details before larger surfaces.
    # Ties retain authoring order to make each rebuild deterministic.
    ranked = sorted(all_cubes,key=lambda e: -sum(a*b for a,b in zip(e[2]["size"],
                                      e[2]["size"][1:]+e[2]["size"][:1])))
    survivors = {(i,j) for i,j,_ in ranked[:budget]}
    for i,bone in enumerate(medium["bones"]):
        if "cubes" in bone:
            bone["cubes"] = [c for j,c in enumerate(bone["cubes"]) if (i,j) in survivors]
    medium["description"]["identifier"] += ".simplified"
    return medium


def projection(cubes, texture, side, box, resolution):
    horizontal, depth = (0,2) if side in ("north","south") else (2,0)
    positive = side in ("south","east")
    low,high = box
    width = high[horizontal]-low[horizontal]
    height = high[1]-low[1]
    tile = Image.new("RGBA",(resolution,resolution))
    def plane_depth(c):
        return c["origin"][depth] + (c["size"][depth] if positive else 0)
    for c in sorted(cubes,key=plane_depth,reverse=not positive):
        face = c["uv"].get(side)
        if face is None:
            continue
        origin,size = c["origin"],c["size"]
        u,v = face["uv"]
        uw,vh = face["uv_size"]
        x0=(origin[horizontal]-low[horizontal])/width
        x1=x0+size[horizontal]/width
        if side in ("south","west"):
            x0,x1=1-x1,1-x0
        y0=(high[1]-origin[1]-size[1])/height
        y1=y0+size[1]/height
        left,top=math.floor(x0*resolution),math.floor(y0*resolution)
        right,bottom=math.ceil(x1*resolution),math.ceil(y1*resolution)
        left,top=max(0,left),max(0,top)
        right,bottom=min(resolution,right),min(resolution,bottom)
        if right > left and bottom > top:
            sprite=texture.transform((right-left,bottom-top),Image.Transform.EXTENT,
                (u,v,u+uw,v+vh),resample=Image.Resampling.NEAREST)
            tile.alpha_composite(sprite,(left,top))
    return tile


def wrapped(geometry):
    return {"format_version":"1.12.0","minecraft:geometry":[geometry]}


def generate(raw, image, actor, budget, resolution):
    if not re.fullmatch(r"[a-z][a-z0-9_]{0,30}:[a-z][a-z0-9_]{0,48}",actor) or actor.startswith("minecraft:"):
        raise ValueError("expected a short custom actor identifier namespace:name")
    if not 1 <= budget <= 32 or not 8 <= resolution <= 128:
        raise ValueError("cube budget 1..32 and sprite resolution 8..128 required")
    image = image.convert("RGBA")
    geom,cubes = validate(raw,image)
    if budget >= len(cubes):
        raise ValueError("simplified budget must actually reduce the original cuboid count")
    namespace,name = actor.split(":")
    base_id = f"geometry.{namespace}.{name}"
    full = copy.deepcopy(geom)
    full["description"]["identifier"] = base_id
    medium = simplified(full,budget)
    simple_faces = sum(len(c["uv"]) for b in medium["bones"] for c in b.get("cubes", []))
    if simple_faces >= sum(len(c["uv"]) for c in cubes):
        raise ValueError("simplified model must use fewer faces")
    low = [min(c["origin"][n] for c in cubes) for n in range(3)]
    high = [max(c["origin"][n]+c["size"][n] for c in cubes) for n in range(3)]
    dims=[b-a for a,b in zip(low,high)]
    center=[(b+a)/2 for a,b in zip(low,high)]
    atlas=Image.new("RGBA",(resolution*4,resolution))
    faces={}
    for i,side in enumerate(SIDES):
        tile=projection(cubes,image,side,(low,high),resolution)
        if tile.getbbox() is None:
            raise ValueError(f"model has no drawable {side} faces for the impostor")
        atlas.paste(tile,(i*resolution,0))
        faces[side]={"uv":[i*resolution,0],"uv_size":[resolution,resolution]}
    # Thin crossed cards avoid degenerate primitives in stock Bedrock packs.
    thx=min(0.015625,dims[0]/2)
    thz=min(0.015625,dims[2]/2)
    cards=[{"origin":[low[0],low[1],center[2]-thz/2],"size":[dims[0],dims[1],thz],
           "uv":{k:faces[k] for k in ("north","south")}},
           {"origin":[center[0]-thx/2,low[1],low[2]],"size":[thx,dims[1],dims[2]],
           "uv":{k:faces[k] for k in ("west","east")}}]
    desc=copy.deepcopy(full["description"])
    desc.update(identifier=base_id+".impostor", texture_width=atlas.width, texture_height=atlas.height)
    far={"description":desc,"bones":[{"name":"root","cubes":cards}]}
    entity={"format_version":"1.10.0","minecraft:client_entity":{"description":{
        "identifier":actor,"runtime_identifier":"minecraft:armor_stand",
        "materials":{"default":"entity_alphatest"},
        "textures":{"full":f"textures/entity/{name}","impostor":f"textures/entity/{name}_impostor"},
        "geometry":{"full":base_id,"simplified":base_id+".simplified","impostor":base_id+".impostor"},
        "render_controllers":[LOD]}}}
    controller={"format_version":"1.8.0","render_controllers":{LOD:{
        "arrays":{"geometries":{GEOMETRY_ARRAY:["Geometry.full","Geometry.simplified","Geometry.impostor"]},
                  "textures":{TEXTURE_ARRAY:["Texture.full","Texture.impostor"]}},
        "geometry":f"{GEOMETRY_ARRAY}[{VIEW_FRACTION} < {SIMPLE_AT_VIEW} ? 0 : ({VIEW_FRACTION} < {IMPOSTOR_AT_VIEW} ? 1 : 2)]",
        "textures":[f"{TEXTURE_ARRAY}[{VIEW_FRACTION} < {IMPOSTOR_AT_VIEW} ? 0 : 1]"],
        "materials":[{"*":"Material.default"}]}}}
    return wrapped(full),wrapped(medium),wrapped(far),atlas,entity,controller


def main():
    ap=argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--geometry",type=Path,required=True)
    ap.add_argument("--texture",type=Path,required=True)
    ap.add_argument("--actor",required=True)
    ap.add_argument("--out",type=Path,required=True)
    ap.add_argument("--cubes",type=int,required=True)
    ap.add_argument("--resolution",type=int,default=32)
    args=ap.parse_args()
    if args.out.exists() or not args.out.parent.is_dir():
        ap.error("choose a new output folder under an existing directory")
    try:
        if args.geometry.stat().st_size > 2*1024*1024 or args.texture.stat().st_size > 16*1024*1024:
            raise ValueError("input exceeds static model size limits")
        raw=json.loads(args.geometry.read_text(encoding="utf-8"))
        with Image.open(args.texture,formats=["PNG"]) as texture:
            if texture.width > 4096 or texture.height > 4096 or getattr(texture,"is_animated",False):
                raise ValueError("expected a static PNG at most 4096×4096")
            full,mid,far,atlas,entity,controller=generate(raw,texture,args.actor,args.cubes,args.resolution)
        _,name=args.actor.split(":")
        fp=f"models/entity/{name}"
        tp=f"textures/entity/{name}"
        cp="render_controllers/sculith_lod.render_controllers.json"
        mapping={"bedrock":args.actor,"java":args.actor,"entity":f"entity/{name}.entity.json",
                 "geometry":fp+".geo.json","texture":tp+".png","controller":cp,
                 "lod":{"simplified_geometry":fp+"_simplified.geo.json",
                        "impostor_geometry":fp+"_impostor.geo.json","impostor_texture":tp+"_impostor.png"}}
        with tempfile.TemporaryDirectory(dir=args.out.parent,prefix=".sculith-lod-") as tmp:
            temp=Path(tmp)/"pack"
            for rel,data in [(mapping["entity"],entity),(mapping["geometry"],full),
                (mapping["lod"]["simplified_geometry"],mid),(mapping["lod"]["impostor_geometry"],far),
                (cp,controller),("model-mapping.json",mapping)]:
                path=temp/rel
                path.parent.mkdir(parents=True,exist_ok=True)
                path.write_text(json.dumps(data,indent=2)+"\n",encoding="utf-8")
            (temp/tp).parent.mkdir(parents=True,exist_ok=True)
            shutil.copyfile(args.texture,temp/mapping["texture"])
            atlas.save(temp/mapping["lod"]["impostor_texture"],format="PNG")
            temp.rename(args.out)
    except (OSError,ValueError,TypeError,KeyError,IndexError) as exc:
        ap.error(str(exc))


if __name__=="__main__":
    main()
