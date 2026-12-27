package main

import (
	"testing"

	"github.com/sandertv/gophertunnel/minecraft/protocol"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

func TestPluginCatalogFollowsLiteralAndSoftEnumIndices(t *testing.T) {
	const literal = protocol.CommandArgValid | protocol.CommandArgEnum
	const soft = protocol.CommandArgValid | protocol.CommandArgSoftEnum
	p := &packet.AvailableCommands{
		EnumValues:   []string{"unload", "load"},
		Enums:        []protocol.CommandEnum{{ValueIndices: []uint32{1}}, {ValueIndices: []uint32{0}}},
		DynamicEnums: []protocol.DynamicEnum{{Type: "SculithActivePlugins"}, {Type: "SculithPluginFiles"}},
		Commands: []protocol.Command{{Name: "plugin", Overloads: []protocol.CommandOverload{
			{Parameters: []protocol.CommandParameter{{Name: "load", Type: literal}, {Type: soft | 1}}},
			{Parameters: []protocol.CommandParameter{{Name: "unload", Type: literal | 1}, {Type: soft}}},
		}}},
	}
	if visible, err := catalog(p); err != nil || !visible {
		t.Fatalf("valid bindings rejected: %v", err)
	}
	for _, values := range [][]uint32{nil, {0}, {1, 0}, {2}} {
		p.Enums[0].ValueIndices = values
		if _, err := catalog(p); err == nil {
			t.Errorf("accepted invalid literal indices %v", values)
		}
	}
	p.Enums[0].ValueIndices = []uint32{1}
	cmd := &p.Commands[0]
	cmd.Overloads = append(cmd.Overloads, cmd.Overloads[0])
	if _, err := catalog(p); err == nil {
		t.Error("accepted duplicate /plugin load")
	}
}
