package dev.sculith.companion;

import java.util.function.BiConsumer;
import net.fabricmc.fabric.api.client.screen.v1.ScreenEvents;
import net.minecraft.client.gui.GuiGraphicsExtractor;
import net.minecraft.client.gui.components.AbstractButton;
import net.minecraft.client.gui.screens.Screen;
import net.minecraft.network.chat.Component;
import net.minecraft.resources.Identifier;

/** Minecraft 26.4 screen hooks. */
abstract class ScreenBridge extends AbstractButton {
    ScreenBridge(Component label) {
        super(0, 0, 1, 1, label);
    }

    static void afterBackground(Screen screen, BiConsumer<Screen, GuiGraphicsExtractor> draw) {
        ScreenEvents.afterBackground(screen).register(draw::accept);
    }

    static void blit(GuiGraphicsExtractor graphics, Identifier texture, int x, int y,
                     int width, int height, int u, int v) {
        graphics.blit(net.minecraft.client.gui.GuiPipeline.TEXTURED, texture, x, y, 0f, 0f, width, height, u, v, u, v);
    }

    protected abstract void draw(GuiGraphicsExtractor graphics, int mouseX, int mouseY);

    @Override
    protected final void extractContents(GuiGraphicsExtractor graphics) {
        draw(graphics, graphics.mouseX(), graphics.mouseY());
    }
}
