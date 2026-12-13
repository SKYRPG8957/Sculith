package main

import (
	"fmt"
	"strings"
	"testing"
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
