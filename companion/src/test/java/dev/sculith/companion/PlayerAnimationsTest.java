package dev.sculith.companion;

import java.nio.file.Files;
import java.nio.file.Path;
import java.util.List;
import java.util.Map;
import net.minecraft.client.model.geom.ModelPart;

/** Run with either supported client classpath. No renderer or login required. */
public final class PlayerAnimationsTest {
    private static void near(float a, float b) {
        if (Math.abs(a - b) > 0.0001f || !Float.isFinite(a)) {
            throw new AssertionError(a + " != " + b);
        }
    }

    private static void curves() {
        var data = """
                {"version":1,"clips":[{"condition":"always","playback":"hold","length":1,
                "replace":true,"channels":[{"bone":"rightArm","property":"rotation",
                "keys":[[0,0,0,0],[0.25,80,0,0],[0.5,80,0,0],[0.75,0,0,0]],
                "catmullrom":[false,true,true,false]}]}]}
                """;
        var arm = new ModelPart(List.of(), Map.of());
        var channel = PlayerAnimations.parse(data).getFirst().channels().getFirst();
        channel.sample(arm, 0.0625f, true);
        near(arm.xRot, -(float) Math.toRadians(16.25));
        channel.sample(arm, 0.375f, true);
        near(arm.xRot, -(float) Math.toRadians(90));
        channel.sample(arm, 1f, true);
        near(arm.xRot, 0f);
        var discontinuous = data.replace("0.5,80", Math.nextDown(0.5f) + ",80").replace("0.75,0", "0.5,-200");
        channel = PlayerAnimations.parse(discontinuous).getFirst().channels().getFirst();
        channel.sample(arm, 0.375f, true);
        near(arm.xRot, -(float) Math.toRadians(85));
        channel.sample(arm, 0.5f, true);
        near(arm.xRot, (float) Math.toRadians(200));
        for (String flags : List.of("true", "false,true", "false,true,true,false,0", "false,true,1,false")) {
            try {
                PlayerAnimations.parse(data.replace("false,true,true,false", flags));
                throw new AssertionError("accepted invalid curve markers");
            } catch (IllegalArgumentException expected) {
                // One boolean for each authored sample, including both sides of a step.
            }
        }
        System.out.println("PASS Companion Catmull-Rom / split tangent / bounded markers");
    }

    private static void layers(Path file) throws Exception {
        var sequence = PlayerAnimations.parse(Files.readString(file));
        if (sequence.size() != 3) throw new AssertionError("layer count");
        var arm = new ModelPart(List.of(), Map.of());
        float[] expected = {15f, 75f, 90f};
        for (int i = 0; i < sequence.size(); i++) {
            var layer = sequence.get(i);
            var channel = layer.channels().getFirst();
            if (channel.bone() != PlayerAnimations.Bone.RIGHTARM) throw new AssertionError("layer arm");
            channel.sample(arm, 0f, layer.replace());
            near(arm.xRot, -(float) Math.toRadians(expected[i]));
        }
        var step = sequence.getFirst().channels().getFirst();
        step.sample(arm, Math.nextDown(0.5f), true);
        near(arm.xRot, -(float) Math.toRadians(15));
        step.sample(arm, 0.5f, true);
        near(arm.xRot, -(float) Math.toRadians(33));
        step.sample(arm, 0.75f, true);
        near(arm.xRot, -(float) Math.toRadians(42));
        var curve = sequence.get(1).channels().get(1);
        curve.sample(arm, 0.375f, true);
        near(arm.y, -9f);
        System.out.println("PASS Companion script order / override / repeated clip / delivered curve");
    }

    public static void main(String[] args) throws Exception {
        String data = args.length == 0 ? """
                {"version":1,"clips":[{"condition":"moving","playback":"loop","length":1,
                "replace":true,"channels":[{"bone":"rightArm","property":"rotation",
                "keys":[[0,0,0,0],[1,90,0,0]]}]}]}
                """ : Files.readString(Path.of(args[0]));
        var clips = PlayerAnimations.parse(data);
        if (clips.size() != 1) throw new AssertionError("clip count");
        var clip = clips.getFirst();
        if (clip.condition() != PlayerAnimations.Trigger.MOVING) throw new AssertionError("walk trigger");
        near(clip.phase(2.5f), 0.5f);
        var track = clip.channels().getFirst();
        if (track.bone() != PlayerAnimations.Bone.RIGHTARM) throw new AssertionError("right arm");
        var arm = new ModelPart(List.of(), Map.of());
        track.sample(arm, 0.5f, true);
        near(arm.xRot, -(float) Math.PI / 4);
        track.sample(arm, 1.0f, false);
        near(arm.xRot, -(float) Math.PI * 0.75f);
        track.sample(arm, 0.0f, true);
        near(arm.xRot, 0.0f);
        data = data.replace("90.0", "90");
        for (String bad : List.of(data.replace("90", "\"q.life_time\""),
                data.replace("rightArm", "unknown"), data.replace("90", "1e60"))) {
            try {
                PlayerAnimations.parse(bad);
                throw new AssertionError("accepted invalid channel");
            } catch (IllegalArgumentException expected) {
                // Only bounded numeric keyframes are supported.
            }
        }
        System.out.println("PASS Companion walk / loop / interpolation / additive / invalid data");
        curves();
        if (args.length > 1) layers(Path.of(args[1]));
    }
}
