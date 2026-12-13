package main

import (
	"fmt"
	"strings"
	"testing"

	"github.com/sandertv/gophertunnel/minecraft/protocol"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

func TestIntroWireForm(t *testing.T) {
	const page = `{"type":"form","title":"스컬리스 테스트 · %d/3","content":"","elements":[
		{"type":"button","text":"이전","image":null},
		{"type":"button","text":"닫기","image":null},
		{"type":"button","text":"다음","image":null}]}`
	for stage, expected := range []struct{ page, response int }{{1, 2}, {2, 0}, {1, 0}, {3, 1}} {
		reply, err := introResponse([]byte(fmt.Sprintf(page, expected.page)), stage)
		if err != nil || string(reply) != fmt.Sprint(expected.response) {
			t.Fatalf("stage %d: got %q, %v", stage, reply, err)
		}
	}
	first := fmt.Sprintf(page, 1)
	for _, invalid := range []string{
		strings.Replace(first, "elements", "buttons", 1),
		strings.Replace(first, "button", "label", 1),
		strings.Replace(first, "닫기", "다음", 1),
		fmt.Sprintf(page, 3),
	} {
		if _, err := introResponse([]byte(invalid), 0); err == nil {
			t.Errorf("invalid first page accepted: %s", invalid)
		}
	}
}

func TestCommandCatalog(t *testing.T) {
	p := &packet.AvailableCommands{
		Enums:      []protocol.CommandEnum{{Type: "mode", ValueIndices: []uint32{0}}},
		EnumValues: []string{"survival"},
		Commands: []protocol.Command{
			{Name: "gamemode", AliasesOffset: ^uint32(0), Overloads: []protocol.CommandOverload{
				{Parameters: []protocol.CommandParameter{{Name: "mode", Type: protocol.CommandArgValid | protocol.CommandArgEnum}}},
				{},
			}},
			{Name: "list", AliasesOffset: 0},
		},
	}
	want, err := commandCatalog(p)
	if err != nil {
		t.Fatal(err)
	}
	p.Commands[0], p.Commands[1] = p.Commands[1], p.Commands[0]
	overloads := p.Commands[1].Overloads
	overloads[0], overloads[1] = overloads[1], overloads[0]
	if got, err := commandCatalog(p); err != nil || got != want {
		t.Fatalf("reordered commands changed the signature: %s, %v", got, err)
	}
	p.Commands[1].Overloads = overloads[1:]
	if got, err := commandCatalog(p); err != nil || got == want {
		t.Fatalf("missing overload was not detected: %s, %v", got, err)
	}
	overloads[1].Parameters[0].Type++
	if _, err := commandCatalog(p); err == nil {
		t.Fatal("accepted an out-of-range enum")
	}
	overloads[1].Parameters[0].Type--
	p.Enums[0].ValueIndices[0]++
	if _, err := commandCatalog(p); err == nil {
		t.Fatal("accepted an out-of-range enum value")
	}
}
