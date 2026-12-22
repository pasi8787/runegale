import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { App } from "./App";

describe("App", () => {
  it("renders_three_pane_skeleton", () => {
    render(<App />);
    expect(screen.getByTestId("sidebar")).toBeTruthy();
    expect(screen.getByTestId("thread-list")).toBeTruthy();
    expect(screen.getByTestId("reading-pane")).toBeTruthy();
  });
});