/*
 * Copyright (C) 2015 The Android Open Source Project
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *      http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

package com.android.internal.os;

/**
 * The receiver of a `SHELL_COMMAND_TRANSACTION` result, in the shape
 * libbinder's C++ `IResultReceiver` gives it
 * (`frameworks/native/libs/binder/IResultReceiver.cpp`, android17-release):
 * the interface token and one `int32`.
 *
 * The Java declaration
 * (`frameworks/base/core/java/com/android/internal/os/IResultReceiver.aidl`)
 * is `send(int resultCode, in Bundle resultData)`. A Java receiver reads a
 * parcel that ends after the `int32` as a null `Bundle`, and the stub
 * generated from this file does not read the `Bundle` marker a Java sender
 * appends, so both directions interoperate.
 *
 * @hide
 */
oneway interface IResultReceiver {
    void send(int resultCode);
}
